//! The node's sender: pushes the outbox to the central in bounded batches, backs off when the
//! central is unreachable or does not acknowledge a row, and keeps a copy of the central's rules.
//!
//! One `tick` is one attempt: build a batch from the oldest due rows, push it, settle the outbox by
//! the central's acknowledgements. A row is only ever deleted by an ack of the `seq` it was read
//! with (`outbox::ack`), so a change made during the push is sent again.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::SqlitePool;

use super::PROTOCOL_VERSION;
pub use super::context::pull::ContextPage;
use super::context::pull::{central_step, context_step};
use super::holder::HolderView;
use super::ingest::{Item, PushReply};
use super::link::{self, NodeCredentials, NodeLink, OsNodeCredentials, node_headers};
use super::outbox::{self, Pending};
use super::payload;
use super::registry::{self, RegistryView};
use super::role::{self, Role};
use super::rules::{self, Rules, Verdict};
use crate::state::AppState;

/// The most rows one push carries.
pub const MAX_BATCH_ROWS: i64 = 200;
/// The most serialized payload bytes one push carries (the gateway's default body cap is 64 MiB,
/// `sidecars/remote/config/config.go`; the central's ingest route caps at 2 MiB).
pub const MAX_BATCH_BYTES: usize = 1 << 20;

const BACKOFF_BASE: Duration = Duration::from_secs(5);
const BACKOFF_CEILING: Duration = Duration::from_secs(15 * 60);
/// How often the loop looks at the outbox.
const POLL: Duration = Duration::from_secs(15);
/// How often the loop re-reads the central's rules.
const RULES_REFRESH: Duration = Duration::from_secs(10 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// What the gateway answers to a session that was revoked or has ended.
const SESSION_INVALID: u16 = 401;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Exponential delay between attempts while the central cannot be reached, plus the sender's tick
/// counter that paces rows the central did not acknowledge (`outbox::next_batch_due`).
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
    ticks: u64,
    /// The most rows the next push may carry while the central keeps refusing multi-row batches:
    /// halved on each refusal until a single row is isolated, doubled back on each success.
    cap: Option<i64>,
}

impl Backoff {
    /// The delay before the next attempt: 5 s doubling up to 15 min, with up to 20 % added by
    /// `jitter` (in `[0, 1)`); never above the ceiling. Counts as one more failure.
    pub fn next_delay(&mut self, jitter: f64) -> Duration {
        let doubled = BACKOFF_BASE.saturating_mul(1u32 << self.failures.min(20));
        let base = doubled.min(BACKOFF_CEILING);
        self.failures = self.failures.saturating_add(1);
        let jitter = if jitter.is_finite() {
            jitter.clamp(0.0, 1.0)
        } else {
            0.0
        };
        base.mul_f64(1.0 + 0.2 * jitter).min(BACKOFF_CEILING)
    }

    /// Forgets the failures: the central answered.
    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

/// A cheap jitter in `[0, 1)`: the clock's sub-second part is enough to de-synchronise nodes.
fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    f64::from(nanos % 1_000_000) / 1_000_000.0
}

#[derive(Debug)]
pub enum PushError {
    /// No answer: the network, the gateway or the central's daemon is down.
    Unreachable,
    /// The central refused this node's protocol and published its rules.
    Outdated(Rules),
    /// Any other refusal (the HTTP status).
    Refused(u16),
}

/// Why a holder move did not happen.
#[derive(Debug)]
pub enum MoveFailure {
    /// The epoch was not the current one; carries the central's current holder.
    Stale(HolderView),
    /// The call itself failed: no answer, or any other refusal.
    Failed(PushError),
}

/// What the sender needs from the central.
#[async_trait]
pub trait Central: Send + Sync {
    async fn push(&self, protocol: u32, items: &[Item]) -> Result<PushReply, PushError>;
    async fn rules(&self) -> Result<Rules, PushError>;
    /// The central's project registry, as this node's device may read it.
    async fn registry(&self) -> Result<RegistryView, PushError>;
    /// One page of a project's context log after `after` (`GET /central/context`).
    async fn context(
        &self,
        project_uid: &str,
        after: i64,
        limit: u32,
    ) -> Result<ContextPage, PushError>;
    /// Names `to_machine_id` the holder of `project_uid` when its epoch is still `expected_epoch`
    /// (`POST /central/holder/move`; a node may only name its own machine).
    async fn move_holder(
        &self,
        project_uid: &str,
        to_machine_id: &str,
        expected_epoch: i64,
    ) -> Result<HolderView, MoveFailure>;
}

/// The real central, over the node's link and the remote gateway.
pub struct HttpCentral {
    link: NodeLink,
    http: reqwest::Client,
}

impl HttpCentral {
    pub fn new(link: NodeLink) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| format!("could not start the network client: {error}"))?;
        Ok(Self { link, http })
    }

    fn headers(&self) -> Result<reqwest::header::HeaderMap, PushError> {
        node_headers(&self.link.session).map_err(|()| PushError::Unreachable)
    }
}

#[async_trait]
impl Central for HttpCentral {
    async fn push(&self, protocol: u32, items: &[Item]) -> Result<PushReply, PushError> {
        let response = self
            .http
            .post(format!("{}/api/central/ingest", self.link.origin))
            .headers(self.headers()?)
            .json(&serde_json::json!({ "protocol": protocol, "items": items }))
            .send()
            .await
            .map_err(|_| PushError::Unreachable)?;
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .map_err(|_| PushError::Refused(status.as_u16()));
        }
        if status == reqwest::StatusCode::CONFLICT {
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            if body["refusal"] == "protocol_outdated"
                && let Ok(rules) = serde_json::from_value(body["rules"].clone())
            {
                return Err(PushError::Outdated(rules));
            }
        }
        Err(PushError::Refused(status.as_u16()))
    }

    async fn rules(&self) -> Result<Rules, PushError> {
        let response = self
            .http
            .get(format!("{}/api/central/rules", self.link.origin))
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|_| PushError::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(PushError::Refused(status.as_u16()));
        }
        response
            .json()
            .await
            .map_err(|_| PushError::Refused(status.as_u16()))
    }

    async fn registry(&self) -> Result<RegistryView, PushError> {
        let response = self
            .http
            .get(format!("{}/api/central/registry", self.link.origin))
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|_| PushError::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(PushError::Refused(status.as_u16()));
        }
        response
            .json()
            .await
            .map_err(|_| PushError::Refused(status.as_u16()))
    }

    async fn context(
        &self,
        project_uid: &str,
        after: i64,
        limit: u32,
    ) -> Result<ContextPage, PushError> {
        let mut url = reqwest::Url::parse(&format!("{}/api/central/context", self.link.origin))
            .map_err(|_| PushError::Unreachable)?;
        url.query_pairs_mut()
            .append_pair("project_uid", project_uid)
            .append_pair("after", &after.to_string())
            .append_pair("limit", &limit.to_string());
        let response = self
            .http
            .get(url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|_| PushError::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(PushError::Refused(status.as_u16()));
        }
        response
            .json()
            .await
            .map_err(|_| PushError::Refused(status.as_u16()))
    }

    async fn move_holder(
        &self,
        project_uid: &str,
        to_machine_id: &str,
        expected_epoch: i64,
    ) -> Result<HolderView, MoveFailure> {
        let response = self
            .http
            .post(format!("{}/api/central/holder/move", self.link.origin))
            .headers(self.headers().map_err(MoveFailure::Failed)?)
            .json(&serde_json::json!({
                "project_uid": project_uid,
                "to_machine_id": to_machine_id,
                "expected_epoch": expected_epoch,
            }))
            .send()
            .await
            .map_err(|_| MoveFailure::Failed(PushError::Unreachable))?;
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .map_err(|_| MoveFailure::Failed(PushError::Refused(status.as_u16())));
        }
        if status == reqwest::StatusCode::CONFLICT {
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            if body["refusal"] == "stale_epoch"
                && let Ok(current) = serde_json::from_value(body["holder"].clone())
            {
                return Err(MoveFailure::Stale(current));
            }
        }
        Err(MoveFailure::Failed(PushError::Refused(status.as_u16())))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TickOutcome {
    /// Nothing due to send.
    Idle,
    /// A push went through (or only dropped rows whose source is gone); `acked` rows left the outbox.
    Sent { acked: usize },
    /// The central could not take a push now: try again after this long.
    Waiting(Duration),
    /// The central's rules do not accept this node's protocol: nothing is sent until they change.
    Outdated,
}

/// One attempt, with the production batch limits.
pub async fn tick(
    pool: &SqlitePool,
    central: &dyn Central,
    backoff: &mut Backoff,
) -> sqlx::Result<TickOutcome> {
    tick_limited(pool, central, backoff, MAX_BATCH_ROWS, MAX_BATCH_BYTES).await
}

async fn tick_limited(
    pool: &SqlitePool,
    central: &dyn Central,
    backoff: &mut Backoff,
    max_rows: i64,
    max_bytes: usize,
) -> sqlx::Result<TickOutcome> {
    backoff.ticks += 1;

    // Version what changed on disk, pull the followed projects and settle the local ones: every
    // tick, whatever the outbox holds.
    context_step(pool, central).await;

    // After an `Outdated` verdict nothing is pushed until the central's rules accept this protocol.
    if rules::stored_verdict(pool).await? == Some(Verdict::Outdated) {
        match central.rules().await {
            Ok(fresh) => {
                rules::store_copy(pool, &fresh).await?;
                if !rules::accepts(&fresh, PROTOCOL_VERSION) {
                    return Ok(TickOutcome::Outdated);
                }
                rules::store_verdict(pool, Verdict::Ok).await?;
            }
            Err(_) => return Ok(TickOutcome::Waiting(backoff.next_delay(jitter()))),
        }
    }

    // Queue the projects whose slug or remote changed since the last tick; an unchanged roster
    // queues nothing.
    let descriptors = registry::local_descriptors(pool).await?;
    outbox::enqueue_projects(pool, &descriptors).await?;

    let rows = backoff.cap.map_or(max_rows, |cap| cap.clamp(1, max_rows));
    let pending = outbox::next_batch_due(pool, rows, backoff.ticks).await?;
    if pending.is_empty() {
        return Ok(TickOutcome::Idle);
    }

    let mut dropped: Vec<Pending> = Vec::new();
    let mut sent: Vec<Pending> = Vec::new();
    let mut items: Vec<Item> = Vec::new();
    let mut bytes = 0usize;
    for row in pending {
        let Some(payload) = payload::build(pool, &row).await? else {
            dropped.push(row);
            continue;
        };
        let size = payload.to_string().len();
        if !items.is_empty() && bytes + size > max_bytes {
            break;
        }
        bytes += size;
        items.push(Item {
            kind: row.kind.clone(),
            source_id: row.source_id.clone(),
            seq: row.seq,
            payload,
        });
        sent.push(row);
    }
    // A row whose source was deleted has nothing to say: settle it without a push.
    let mut removed = if dropped.is_empty() {
        0
    } else {
        outbox::ack(pool, &dropped).await?
    };
    if items.is_empty() {
        return Ok(if removed > 0 {
            TickOutcome::Sent {
                acked: removed as usize,
            }
        } else {
            TickOutcome::Idle
        });
    }

    match central.push(PROTOCOL_VERSION, &items).await {
        Ok(reply) if reply.refusal.is_some() => {
            Ok(TickOutcome::Waiting(backoff.next_delay(jitter())))
        }
        Ok(reply) => {
            let (acked, unacked): (Vec<Pending>, Vec<Pending>) =
                sent.into_iter().partition(|row| {
                    reply.accepted.iter().any(|ack| {
                        ack.kind == row.kind && ack.source_id == row.source_id && ack.seq == row.seq
                    })
                });
            removed += outbox::ack(pool, &acked).await?;
            // Sent but not acknowledged (e.g. a kind the central does not know): one more failed
            // attempt, which lengthens the row's own retry interval.
            outbox::fail(pool, &unacked, "not acknowledged by the central").await?;
            rules::store_verdict(pool, Verdict::Ok).await?;
            link::note_session_refused(pool, false).await?;
            backoff.reset();
            backoff.cap = backoff
                .cap
                .map(|cap| cap.saturating_mul(2))
                .filter(|cap| *cap < max_rows);
            // The central answered: refresh this node's copy of the registry. A failure here
            // leaves the previous copy (and its time) in place.
            refresh_registry(pool, central).await?;
            Ok(TickOutcome::Sent {
                acked: removed as usize,
            })
        }
        Err(PushError::Outdated(fresh)) => {
            rules::store_copy(pool, &fresh).await?;
            rules::store_verdict(pool, Verdict::Outdated).await?;
            Ok(TickOutcome::Outdated)
        }
        Err(PushError::Unreachable) => {
            // The whole batch is untouched: the fault is not any one row's, so no attempt is counted.
            Ok(TickOutcome::Waiting(backoff.next_delay(jitter())))
        }
        Err(PushError::Refused(SESSION_INVALID)) => {
            // The central stopped accepting this machine. No row is at fault, so none is counted.
            link::note_session_refused(pool, true).await?;
            Ok(TickOutcome::Waiting(backoff.next_delay(jitter())))
        }
        Err(PushError::Refused(status)) => {
            // One bad row (too large, malformed) makes the central refuse the whole batch. Retry with
            // smaller batches until it is alone, then count the attempt on that row so its own
            // backoff sinks it behind the rest; the other rows keep flowing.
            if sent.len() > 1 {
                backoff.cap = Some((sent.len() as i64 / 2).max(1));
            } else {
                outbox::fail(pool, &sent, &format!("refused by the central ({status})")).await?;
            }
            Ok(TickOutcome::Waiting(backoff.next_delay(jitter())))
        }
    }
}

/// Re-reads the central's rules into this node's copy, and notes whether it still accepts this
/// node's session: an idle node has nothing to push and learns of its removal here.
async fn refresh_rules(pool: &SqlitePool, central: &dyn Central) -> sqlx::Result<()> {
    match central.rules().await {
        Ok(fresh) => {
            link::note_session_refused(pool, false).await?;
            rules::store_copy(pool, &fresh).await
        }
        Err(PushError::Refused(SESSION_INVALID)) => link::note_session_refused(pool, true).await,
        Err(_) => Ok(()),
    }
}

/// Re-reads the central's project registry into this node's copy. An unreadable registry leaves the
/// previous copy (and its time) in place.
async fn refresh_registry(pool: &SqlitePool, central: &dyn Central) -> sqlx::Result<()> {
    if let Ok(view) = central.registry().await {
        let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        registry::store_copy(pool, &view, &stamp).await?;
    }
    Ok(())
}

/// Runs for the life of the daemon: while the role is `node` and a link exists, pushes the outbox
/// and keeps the central's rules copy fresh. Polls on a timer; it does not wait on the outbox.
pub async fn run_loop(state: AppState) {
    let mut backoff = Backoff::default();
    let mut last_rules: Option<tokio::time::Instant> = None;
    let mut wait = POLL;
    let mut was_waiting = false;
    loop {
        tokio::time::sleep(wait).await;
        wait = POLL;
        match role::get(&state.pool).await {
            Ok(Role::Node) => {}
            Ok(Role::Central) => {
                central_step(&state.pool).await;
                continue;
            }
            _ => continue,
        }
        let link = match tokio::task::spawn_blocking(|| OsNodeCredentials.load()).await {
            Ok(Ok(Some(link))) => link,
            _ => continue,
        };
        let central = match HttpCentral::new(link) {
            Ok(central) => central,
            Err(error) => {
                tracing::warn!(%error, "the central sender could not start");
                continue;
            }
        };
        if last_rules.is_none_or(|at| at.elapsed() >= RULES_REFRESH) {
            if let Err(error) = refresh_rules(&state.pool, &central).await {
                tracing::warn!(%error, "the central's rules could not be stored");
            }
            // The registry copy follows the same schedule, so an idle node (nothing to push) still
            // learns of the other nodes' projects.
            if let Err(error) = refresh_registry(&state.pool, &central).await {
                tracing::warn!(%error, "the central's registry could not be stored");
            }
            last_rules = Some(tokio::time::Instant::now());
        }
        match tick(&state.pool, &central, &mut backoff).await {
            Ok(TickOutcome::Waiting(delay)) => {
                was_waiting = true;
                wait = delay;
            }
            Ok(TickOutcome::Sent { acked }) => {
                if was_waiting {
                    // Reachable again: re-read the rules on the next pass.
                    last_rules = None;
                    was_waiting = false;
                }
                if acked > 0 {
                    wait = Duration::ZERO;
                }
            }
            Ok(TickOutcome::Outdated) => wait = RULES_REFRESH,
            Ok(TickOutcome::Idle) => {}
            Err(error) => tracing::warn!(%error, "the central sender hit a storage error"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::ingest::Ack;
    use crate::central::{LINK_KEY, meta_set};
    use std::collections::{HashSet, VecDeque};
    use std::sync::Mutex;

    fn rules_window(min: u32, max: u32) -> Rules {
        Rules {
            protocol: PROTOCOL_VERSION,
            min_protocol: min,
            max_protocol: max,
            workflow_bundle: String::new(),
            central_machine_id: "central".into(),
        }
    }

    struct Fake {
        pushes: Mutex<Vec<Vec<(String, String)>>>,
        /// Source ids the central accepted, in order: what "delivered" means.
        delivered: Mutex<Vec<String>>,
        script: Mutex<VecDeque<Result<PushReply, PushError>>>,
        never_ack: Mutex<HashSet<String>>,
        rules: Mutex<Rules>,
        touch_run: Mutex<Option<(SqlitePool, i64)>>,
        registry: Mutex<Option<RegistryView>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                pushes: Mutex::default(),
                delivered: Mutex::default(),
                script: Mutex::default(),
                never_ack: Mutex::default(),
                rules: Mutex::new(rules_window(1, 1)),
                touch_run: Mutex::default(),
                registry: Mutex::default(),
            }
        }

        fn push_count(&self) -> usize {
            self.pushes.lock().unwrap().len()
        }

        fn seen_keys(&self) -> Vec<String> {
            self.delivered.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Central for Fake {
        async fn push(&self, _protocol: u32, items: &[Item]) -> Result<PushReply, PushError> {
            self.pushes.lock().unwrap().push(
                items
                    .iter()
                    .map(|i| (i.kind.clone(), i.source_id.clone()))
                    .collect(),
            );
            let touch = self.touch_run.lock().unwrap().take();
            if let Some((pool, id)) = touch {
                sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            if let Some(scripted) = self.script.lock().unwrap().pop_front() {
                return scripted;
            }
            let never = self.never_ack.lock().unwrap().clone();
            let accepted: Vec<Ack> = items
                .iter()
                .filter(|i| !never.contains(&i.source_id))
                .map(|i| Ack {
                    kind: i.kind.clone(),
                    source_id: i.source_id.clone(),
                    seq: i.seq,
                })
                .collect();
            self.delivered
                .lock()
                .unwrap()
                .extend(accepted.iter().map(|a| a.source_id.clone()));
            Ok(PushReply {
                accepted,
                refusal: None,
            })
        }

        async fn rules(&self) -> Result<Rules, PushError> {
            Ok(self.rules.lock().unwrap().clone())
        }

        async fn registry(&self) -> Result<RegistryView, PushError> {
            self.registry
                .lock()
                .unwrap()
                .clone()
                .ok_or(PushError::Unreachable)
        }

        async fn context(
            &self,
            _project_uid: &str,
            _after: i64,
            _limit: u32,
        ) -> Result<ContextPage, PushError> {
            Err(PushError::Unreachable)
        }

        async fn move_holder(
            &self,
            _project_uid: &str,
            _to_machine_id: &str,
            _expected_epoch: i64,
        ) -> Result<HolderView, MoveFailure> {
            Err(MoveFailure::Failed(PushError::Unreachable))
        }
    }

    async fn joined_pool() -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        meta_set(&pool, LINK_KEY, "{}").await.unwrap();
        pool
    }

    async fn insert_run(pool: &SqlitePool) -> i64 {
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    async fn outbox_rows(pool: &SqlitePool) -> Vec<(String, i64, i64)> {
        sqlx::query_as("SELECT source_id, seq, attempts FROM outbox ORDER BY rowid")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// `(source_id, attempts)` of every queued row, oldest first.
    async fn outbox_attempts(pool: &SqlitePool) -> Vec<(String, i64)> {
        outbox_rows(pool)
            .await
            .into_iter()
            .map(|(id, _, attempts)| (id, attempts))
            .collect()
    }

    #[tokio::test]
    async fn a_batch_is_sent_and_only_the_acked_rows_leave_the_outbox() {
        let pool = joined_pool().await;
        let ids = [
            insert_run(&pool).await,
            insert_run(&pool).await,
            insert_run(&pool).await,
        ];
        let fake = Fake::new();
        fake.never_ack.lock().unwrap().insert(ids[2].to_string());
        let outcome = tick(&pool, &fake, &mut Backoff::default()).await.unwrap();
        assert_eq!(outcome, TickOutcome::Sent { acked: 2 });
        assert_eq!(outbox_attempts(&pool).await, vec![(ids[2].to_string(), 1)]);
    }

    #[tokio::test]
    async fn a_push_refreshes_the_registry_copy_and_an_unreachable_registry_keeps_the_old_one() {
        let pool = joined_pool().await;
        insert_run(&pool).await;
        let fake = Fake::new();
        // The central cannot be read for its registry: the copy stays empty, the push still lands.
        let outcome = tick(&pool, &fake, &mut Backoff::default()).await.unwrap();
        assert_eq!(outcome, TickOutcome::Sent { acked: 1 });
        assert_eq!(registry::read_copy(&pool).await.unwrap().synced_at, None);

        insert_run(&pool).await;
        *fake.registry.lock().unwrap() = Some(RegistryView {
            projects: vec![registry::RegistryProject {
                project_uid: "u1".into(),
                slug: "app".into(),
                remote: None,
                machines: Vec::new(),
                holder: None,
            }],
            synced_at: None,
        });
        tick(&pool, &fake, &mut Backoff::default()).await.unwrap();
        let copy = registry::read_copy(&pool).await.unwrap();
        assert_eq!(copy.projects.len(), 1);
        assert!(copy.synced_at.is_some());

        let kept = copy.synced_at.clone();
        *fake.registry.lock().unwrap() = None;
        insert_run(&pool).await;
        tick(&pool, &fake, &mut Backoff::default()).await.unwrap();
        assert_eq!(registry::read_copy(&pool).await.unwrap().synced_at, kept);
    }

    #[tokio::test]
    async fn an_unreachable_central_keeps_every_row_and_backs_off() {
        let pool = joined_pool().await;
        insert_run(&pool).await;
        insert_run(&pool).await;
        let before = outbox_rows(&pool).await;
        let fake = Fake::new();
        let mut backoff = Backoff::default();
        let mut last = Duration::ZERO;
        for round in 0..12 {
            fake.script
                .lock()
                .unwrap()
                .push_back(Err(PushError::Unreachable));
            let TickOutcome::Waiting(delay) = tick(&pool, &fake, &mut backoff).await.unwrap()
            else {
                panic!("an unreachable central must make the sender wait");
            };
            assert!(delay <= BACKOFF_CEILING, "round {round}: {delay:?}");
            if round < 6 {
                assert!(delay > last, "round {round}: {delay:?} after {last:?}");
            }
            last = delay;
            assert_eq!(outbox_rows(&pool).await, before);
        }
        assert_eq!(last, BACKOFF_CEILING);
    }

    #[test]
    fn backoff_doubles_from_five_seconds_and_jitter_adds_at_most_a_fifth() {
        let mut backoff = Backoff::default();
        assert_eq!(backoff.next_delay(0.0), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(0.0), Duration::from_secs(10));
        let mut backoff = Backoff::default();
        assert_eq!(backoff.next_delay(0.5), Duration::from_secs(5).mul_f64(1.1));
    }

    #[tokio::test]
    async fn a_node_offline_for_days_delivers_everything_once_in_order() {
        let pool = joined_pool().await;
        let mut expected = Vec::new();
        for _ in 0..500 {
            expected.push(insert_run(&pool).await.to_string());
        }
        let fake = Fake::new();
        let mut backoff = Backoff::default();
        for _ in 0..10 {
            fake.script
                .lock()
                .unwrap()
                .push_back(Err(PushError::Unreachable));
            assert!(matches!(
                tick(&pool, &fake, &mut backoff).await.unwrap(),
                TickOutcome::Waiting(_)
            ));
        }
        while tick(&pool, &fake, &mut backoff).await.unwrap() != TickOutcome::Idle {}
        assert_eq!(fake.seen_keys(), expected);
        assert!(
            fake.pushes
                .lock()
                .unwrap()
                .iter()
                .all(|b| b.len() as i64 <= MAX_BATCH_ROWS)
        );
        assert!(outbox_rows(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_batch_is_cut_at_the_byte_limit() {
        let pool = joined_pool().await;
        for _ in 0..5 {
            insert_run(&pool).await;
        }
        let one = payload::build(
            &pool,
            &Pending {
                kind: "runs".into(),
                source_id: "1".into(),
                seq: 1,
            },
        )
        .await
        .unwrap()
        .unwrap()
        .to_string()
        .len();
        let fake = Fake::new();
        let mut backoff = Backoff::default();
        // Room for two payloads, not three.
        let limit = one * 2 + one / 2;
        tick_limited(&pool, &fake, &mut backoff, MAX_BATCH_ROWS, limit)
            .await
            .unwrap();
        assert_eq!(fake.pushes.lock().unwrap()[0].len(), 2);
        // A single payload above the limit still goes alone, so it can never wedge the queue.
        tick_limited(&pool, &fake, &mut backoff, MAX_BATCH_ROWS, 1)
            .await
            .unwrap();
        assert_eq!(fake.pushes.lock().unwrap()[1].len(), 1);
    }

    #[tokio::test]
    async fn a_row_deleted_before_sending_is_dropped_without_a_push() {
        let pool = joined_pool().await;
        let id = insert_run(&pool).await;
        sqlx::query("DELETE FROM runs WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(outbox_rows(&pool).await.len(), 1);
        let fake = Fake::new();
        let outcome = tick(&pool, &fake, &mut Backoff::default()).await.unwrap();
        assert_eq!(outcome, TickOutcome::Sent { acked: 1 });
        assert_eq!(fake.push_count(), 0);
        assert!(outbox_rows(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_run_updated_during_the_push_is_sent_again() {
        let pool = joined_pool().await;
        let id = insert_run(&pool).await;
        let fake = Fake::new();
        *fake.touch_run.lock().unwrap() = Some((pool.clone(), id));
        let mut backoff = Backoff::default();
        let first_seq = outbox_rows(&pool).await[0].1;
        tick(&pool, &fake, &mut backoff).await.unwrap();
        let left = outbox_rows(&pool).await;
        assert_eq!(left.len(), 1);
        assert!(
            left[0].1 > first_seq,
            "the change made during the push has a newer seq"
        );
        assert_eq!(left[0].2, 0);
        tick(&pool, &fake, &mut backoff).await.unwrap();
        assert!(outbox_rows(&pool).await.is_empty());
        assert_eq!(fake.push_count(), 2);
    }

    #[tokio::test]
    async fn a_removed_node_says_so_blames_no_row_and_recovers_when_accepted_again() {
        let pool = joined_pool().await;
        let id = insert_run(&pool).await;
        let fake = Fake::new();
        let refusal = || Err(PushError::Refused(SESSION_INVALID));
        fake.script.lock().unwrap().push_back(refusal());
        let mut backoff = Backoff::default();
        let outcome = tick(&pool, &fake, &mut backoff).await.unwrap();
        assert!(matches!(outcome, TickOutcome::Waiting(_)));
        assert!(link::session_refused(&pool).await.unwrap());
        assert_eq!(outbox_attempts(&pool).await, vec![(id.to_string(), 0)]);

        // Any other refusal says nothing about the session.
        fake.script
            .lock()
            .unwrap()
            .push_back(Err(PushError::Refused(500)));
        tick(&pool, &fake, &mut backoff).await.unwrap();
        assert!(link::session_refused(&pool).await.unwrap());

        refresh_rules(&pool, &fake).await.unwrap();
        assert!(!link::session_refused(&pool).await.unwrap());
    }

    #[tokio::test]
    async fn an_outdated_reply_stores_the_verdict_and_stops_pushing_until_the_rules_change() {
        let pool = joined_pool().await;
        insert_run(&pool).await;
        let fake = Fake::new();
        *fake.rules.lock().unwrap() = rules_window(3, 3);
        fake.script
            .lock()
            .unwrap()
            .push_back(Err(PushError::Outdated(rules_window(3, 3))));
        let mut backoff = Backoff::default();
        assert_eq!(
            tick(&pool, &fake, &mut backoff).await.unwrap(),
            TickOutcome::Outdated
        );
        assert_eq!(
            rules::stored_verdict(&pool).await.unwrap(),
            Some(Verdict::Outdated)
        );
        assert_eq!(rules::stored_copy(&pool).await, Some(rules_window(3, 3)));

        assert_eq!(
            tick(&pool, &fake, &mut backoff).await.unwrap(),
            TickOutcome::Outdated
        );
        assert_eq!(
            fake.push_count(),
            1,
            "no push while the rules still refuse this protocol"
        );
        assert_eq!(outbox_rows(&pool).await.len(), 1);

        *fake.rules.lock().unwrap() = rules_window(2, 3);
        assert_eq!(
            tick(&pool, &fake, &mut backoff).await.unwrap(),
            TickOutcome::Sent { acked: 1 }
        );
        assert_eq!(
            rules::stored_verdict(&pool).await.unwrap(),
            Some(Verdict::Ok)
        );
    }

    #[tokio::test]
    async fn an_ok_push_stores_an_ok_verdict() {
        let pool = joined_pool().await;
        insert_run(&pool).await;
        tick(&pool, &Fake::new(), &mut Backoff::default())
            .await
            .unwrap();
        assert_eq!(
            rules::stored_verdict(&pool).await.unwrap(),
            Some(Verdict::Ok)
        );
    }

    #[tokio::test]
    async fn backoff_resets_after_a_success() {
        let pool = joined_pool().await;
        insert_run(&pool).await;
        let fake = Fake::new();
        let mut backoff = Backoff::default();
        for _ in 0..3 {
            fake.script
                .lock()
                .unwrap()
                .push_back(Err(PushError::Unreachable));
            tick(&pool, &fake, &mut backoff).await.unwrap();
        }
        assert_eq!(
            tick(&pool, &fake, &mut backoff).await.unwrap(),
            TickOutcome::Sent { acked: 1 }
        );
        assert_eq!(backoff.next_delay(0.0), BACKOFF_BASE);
    }

    #[tokio::test]
    async fn a_never_acked_row_does_not_block_newer_rows_and_is_retried_ever_more_rarely() {
        let pool = joined_pool().await;
        let poison = insert_run(&pool).await;
        let fake = Fake::new();
        fake.never_ack.lock().unwrap().insert(poison.to_string());
        let mut backoff = Backoff::default();
        tick(&pool, &fake, &mut backoff).await.unwrap();
        assert_eq!(outbox_attempts(&pool).await, vec![(poison.to_string(), 1)]);

        // More than one batch of newer rows arrives behind it.
        for _ in 0..(MAX_BATCH_ROWS + 50) {
            insert_run(&pool).await;
        }
        for _ in 0..4 {
            tick(&pool, &fake, &mut backoff).await.unwrap();
        }
        let left = outbox_rows(&pool).await;
        assert_eq!(left.len(), 1, "only the never-acked row remains: {left:?}");
        assert_eq!(left[0].0, poison.to_string());

        // 30 more ticks: the row is offered only on its backed-off ticks, not on every one.
        let before = fake.push_count();
        for _ in 0..30 {
            tick(&pool, &fake, &mut backoff).await.unwrap();
        }
        let retries = fake.push_count() - before;
        assert!(
            retries < 10,
            "{retries} retries in 30 ticks is not a backoff"
        );
    }

    #[tokio::test]
    async fn an_idle_tick_leaves_the_registry_copy_to_the_scheduled_refresh() {
        let pool = joined_pool().await;
        let fake = Fake::new();
        *fake.registry.lock().unwrap() = Some(RegistryView {
            projects: vec![registry::RegistryProject {
                project_uid: "u1".into(),
                slug: "app".into(),
                remote: None,
                machines: Vec::new(),
                holder: None,
            }],
            synced_at: None,
        });
        // Nothing queued: a tick is idle and does not touch the copy ...
        let outcome = tick(&pool, &fake, &mut Backoff::default()).await.unwrap();
        assert_eq!(outcome, TickOutcome::Idle);
        assert_eq!(registry::read_copy(&pool).await.unwrap().synced_at, None);
        // ... which is what the loop's own refresh is for.
        refresh_registry(&pool, &fake).await.unwrap();
        let copy = registry::read_copy(&pool).await.unwrap();
        assert_eq!(copy.projects.len(), 1);
        assert!(copy.synced_at.is_some());
    }

    #[tokio::test]
    async fn one_refused_row_is_isolated_and_the_good_rows_are_delivered() {
        let pool = joined_pool().await;
        let mut ids = Vec::new();
        for _ in 0..8 {
            ids.push(insert_run(&pool).await.to_string());
        }
        let bad = ids[3].clone();
        let fake = Fake::new();
        let mut backoff = Backoff::default();
        for _ in 0..40 {
            // The central refuses (413) any batch that carries the bad row.
            let rows = backoff.cap.unwrap_or(MAX_BATCH_ROWS);
            let next = outbox::next_batch_due(&pool, rows, backoff.ticks + 1)
                .await
                .unwrap();
            if next.iter().any(|row| row.source_id == bad) {
                fake.script
                    .lock()
                    .unwrap()
                    .push_back(Err(PushError::Refused(413)));
            }
            tick(&pool, &fake, &mut backoff).await.unwrap();
        }
        let delivered = fake.seen_keys();
        for id in ids.iter().filter(|id| **id != bad) {
            assert!(delivered.contains(id), "run {id} was never delivered");
        }
        assert!(!delivered.contains(&bad));
        let left = outbox_attempts(&pool).await;
        assert_eq!(left.len(), 1, "only the bad row remains: {left:?}");
        assert_eq!(left[0].0, bad);
        assert!(left[0].1 >= 1, "its attempts grow so it sinks");
    }
}
