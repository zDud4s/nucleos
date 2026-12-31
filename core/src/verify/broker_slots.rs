//! When the executor may hand a unit to the heavy broker, and which queued units go first.
//!
//! The broker (`scripts/heavy.py`) has a handful of target slots. A unit handed to it while none is
//! free only waits there, showing `running`, where the executor's priority does not apply. So a
//! brokered unit stays `queued` until the broker reports room, read from `heavy.py status --json`.
//! A broker that cannot be asked gates nothing.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::SqlitePool;

use nucleos_base::verify_sched::{self, Candidate};

use crate::verify::runs::{ORIGIN_VERIFY, STATUS_QUEUED};

/// Where the broker's state comes from; `None` when it cannot be asked.
pub(super) type Source =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Value>> + Send>> + Send + Sync>;

/// How long a unit handed over but never listed by the broker still counts against its free
/// slots: a unit whose command takes no broker admission is never listed.
const UNLISTED_GRACE: Duration = Duration::from_secs(120);

/// `probe` boxed as a [`Source`].
pub(super) fn source_of<F, Fut>(probe: F) -> Source
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<Value>> + Send + 'static,
{
    Arc::new(move || -> Pin<Box<dyn Future<Output = Option<Value>> + Send>> { Box::pin(probe()) })
}

#[derive(Debug)]
pub(super) struct BrokerSlots {
    /// Target slots nobody holds or is already waiting for.
    free: usize,
    /// The `--agent` of everything the broker holds or has queued.
    agents: HashSet<String>,
}

fn parse(status: &Value) -> Option<BrokerSlots> {
    let slots = status.get("slots")?;
    // Zero slots is the broker saying it could not count them.
    let total = slots.get("total")?.as_u64().filter(|total| *total > 0)?;
    let free = slots.get("free")?.as_u64()?.min(total);
    let number = |key: &str| status.get(key).and_then(Value::as_u64);
    let weight_full = matches!(
        (number("held_weight"), number("capacity")),
        (Some(held), Some(capacity)) if held >= capacity
    );
    let free = if weight_full {
        0
    } else {
        free.saturating_sub(number("queue").unwrap_or(0))
    };
    let agents = status
        .get("agents")
        .and_then(Value::as_array)
        .map(|agents| {
            agents
                .iter()
                .filter_map(|agent| agent.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(BrokerSlots {
        free: usize::try_from(free).unwrap_or(usize::MAX),
        agents,
    })
}

/// Asks the broker how much room it has. Call it without holding the executor's lock.
pub(super) async fn broker_free_slots(source: &Source) -> Option<BrokerSlots> {
    parse(&source().await?)
}

/// The `--agent` under which the broker lists what unit `id` runs.
pub(super) fn agent_name(id: i64) -> String {
    format!("verify-unit-{id}")
}

/// What the executor remembers between passes about the units it handed to the broker.
#[derive(Default)]
pub(super) struct Admission {
    /// Handed over and not yet listed by the broker.
    unlisted: HashMap<i64, Instant>,
    /// Gate-script units in flight, with whether each is urgent.
    gate_scripts: HashMap<i64, bool>,
    /// Units are queued only for want of a broker slot, so the worker must look again soon:
    /// a slot freed by another command signals nobody.
    pub waiting: bool,
}

impl Admission {
    /// Forgets the units the broker now lists (its own counts cover them) and the expired ones.
    pub fn observe(&mut self, slots: &BrokerSlots) {
        self.unlisted.retain(|id, since| {
            since.elapsed() < UNLISTED_GRACE && !slots.agents.contains(&agent_name(*id))
        });
    }

    /// The room left once the units still on their way to the broker are counted.
    pub fn free(&self, slots: &BrokerSlots) -> usize {
        slots.free.saturating_sub(self.unlisted.len())
    }

    /// Whether a unit may start with no free slot. A gate script holds none itself and queues each
    /// of its steps in the broker, so one per tier always goes: waiting for an empty broker queue
    /// could starve it for ever.
    pub fn may_bypass(&self, gate_script: bool, urgent: bool) -> bool {
        gate_script && !self.gate_scripts.values().any(|other| *other >= urgent)
    }

    pub fn hand_over(&mut self, id: i64, gate_script: bool, urgent: bool) {
        self.unlisted.insert(id, Instant::now());
        if gate_script {
            self.gate_scripts.insert(id, urgent);
        }
    }

    pub fn release(&mut self, id: i64) {
        self.unlisted.remove(&id);
        self.gate_scripts.remove(&id);
    }
}

/// The queued units admitted ahead of the rest: the post-merge family and the landing (merge
/// queue) gates. A read error leaves every unit in one tier.
pub(super) async fn urgent_units(pool: &SqlitePool) -> HashSet<i64> {
    let rows: sqlx::Result<Vec<i64>> = sqlx::query_scalar(
        "SELECT r.id FROM verify_runs r \
         LEFT JOIN verify_requests q ON r.origin = ? AND q.id = r.origin_id \
         WHERE r.status = ? AND (r.requested_by IN ('postgate', 'flake-check', 'bisect') \
         OR q.caller LIKE 'merge:%')",
    )
    .bind(ORIGIN_VERIFY)
    .bind(STATUS_QUEUED)
    .fetch_all(pool)
    .await;
    match rows {
        Ok(ids) => ids.into_iter().collect(),
        Err(error) => {
            tracing::warn!(%error, "verify executor: cannot tell which units are urgent");
            HashSet::new()
        }
    }
}

/// Candidates split into the urgent ones and the rest.
pub(super) type Tiers<'a> = (Vec<Candidate<'a>>, Vec<Candidate<'a>>);

pub(super) fn tiers<'a>(candidates: Vec<Candidate<'a>>, urgent: &HashSet<i64>) -> Tiers<'a> {
    candidates
        .into_iter()
        .partition(|candidate| urgent.contains(&candidate.id))
}

/// `verify_sched::pick` among the urgent candidates, then among the rest.
pub(super) fn pick_tiered(
    (urgent, rest): &Tiers<'_>,
    free: i64,
    last_start: &HashMap<Option<String>, u64>,
    now_ms: i64,
    aging_ms: i64,
) -> Option<i64> {
    verify_sched::pick(urgent, free, last_start, now_ms, aging_ms)
        .or_else(|| verify_sched::pick(rest, free, last_start, now_ms, aging_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(free: u64, queue: u64, held_weight: u64) -> Value {
        json!({"capacity": 8, "held_weight": held_weight, "queue": queue,
               "slots": {"total": 4, "free": free}, "agents": ["verify-unit-7"]})
    }

    #[test]
    fn free_slots_count_the_broker_queue_and_the_weight() {
        let free = |value: Value| parse(&value).map(|slots| slots.free);
        assert_eq!(free(status(3, 1, 2)), Some(2));
        assert_eq!(free(status(1, 5, 2)), Some(0));
        assert_eq!(free(status(3, 0, 8)), Some(0));
        // Unreadable: no gate at all.
        assert_eq!(free(json!({"slots": {"total": 0, "free": 0}})), None);
        assert_eq!(free(json!({})), None);
    }

    #[test]
    fn a_handed_over_unit_counts_until_the_broker_lists_it() {
        let slots = parse(&status(2, 0, 0)).unwrap();
        let mut admission = Admission::default();
        admission.hand_over(7, false, false);
        admission.hand_over(8, false, false);
        assert_eq!(admission.free(&slots), 0);
        admission.observe(&slots);
        assert_eq!(admission.free(&slots), 1, "7 is listed, 8 is not");
        admission.release(8);
        assert_eq!(admission.free(&slots), 2);
    }

    #[test]
    fn one_gate_script_per_tier_goes_without_a_slot() {
        let mut admission = Admission::default();
        assert!(!admission.may_bypass(false, true));
        admission.hand_over(1, true, false);
        assert!(!admission.may_bypass(true, false));
        assert!(admission.may_bypass(true, true), "behind no urgent one");
        admission.hand_over(2, true, true);
        assert!(!admission.may_bypass(true, true));
    }
}
