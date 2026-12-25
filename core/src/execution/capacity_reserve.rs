//! §spec reserva-capacidade-e-paralelismo
//!
//! Capacity a project keeps free from the others while it has demand:
//! `autopilot_state.reserved_slots` / `reserved_gates`. This file reads and writes the two columns,
//! does the arithmetic (cap, clamp, unmet) and remembers in memory which projects asked lately.
//!
//! `concurrency::room_for_on` asks it last, after every other wall. Gate units are stored here and
//! enforced by the verify executor.

use crate::execution::concurrency;
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long one sign of demand keeps a project's reserve held. The same as the finishers' TTL: the
/// slowest retry cadence, three times over.
const DEMAND_TTL: Duration = Duration::from_secs(180);

/// Project -> when it last showed demand. In memory only: after a restart the next refusal of the
/// project writes it again.
static DEMAND: std::sync::Mutex<Option<HashMap<String, Instant>>> = std::sync::Mutex::new(None);

/// Whether the last evaluation had to truncate the reserves, so the log says it once per change.
static CLAMPED: AtomicBool = AtomicBool::new(false);

/// Records that `project_id` wants to run something.
pub fn note_demand(project_id: &str) {
    note_demand_at(project_id, Instant::now());
}

/// A request of `project_id` was refused: it wants a slot it does not have.
pub fn note_demand_refused(project_id: &str) {
    note_demand(project_id);
}

/// [`note_demand`] at a given instant, so a test can place it in the past.
pub fn note_demand_at(project_id: &str, at: Instant) {
    DEMAND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(Default::default)
        .insert(project_id.to_owned(), at);
}

/// Whether `project_id` showed demand within `DEMAND_TTL`. Holding a slot is demand too, and the
/// caller counts that from the database.
pub fn demand(project_id: &str) -> bool {
    DEMAND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|map| map.get(project_id))
        .is_some_and(|at| Instant::now().saturating_duration_since(*at) < DEMAND_TTL)
}

/// One project's two configured numbers.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow, serde::Serialize)]
pub struct Reservation {
    pub project_id: String,
    pub reserved_slots: i64,
    pub reserved_gates: i64,
}

/// The reserved slots of one project. A missing row or a failed read is 0: no reservation.
pub async fn reserved_slots(pool: &SqlitePool, project_id: &str) -> i64 {
    let read: sqlx::Result<Option<i64>> =
        sqlx::query_scalar("SELECT reserved_slots FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await;
    match read {
        Ok(slots) => slots.unwrap_or(0).max(0),
        Err(error) => {
            tracing::warn!(%project_id, %error, "could not read the reserved slots; reading 0");
            0
        }
    }
}

/// Every project's two numbers, in project order. A failed read is an empty list: no reservation.
pub async fn reservations(pool: &SqlitePool) -> Vec<Reservation> {
    let read = sqlx::query_as(
        "SELECT project_id, reserved_slots, reserved_gates FROM autopilot_state
         ORDER BY project_id",
    )
    .fetch_all(pool)
    .await;
    read.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not read the reserved capacity; reading 0");
        Vec::new()
    })
}

/// What one project with a reservation brings to the arithmetic.
#[derive(Debug, Clone)]
pub struct Claimant {
    pub project_id: String,
    pub reserved: i64,
    pub slots_limit: i64,
    pub held: i64,
    pub demand: bool,
}

/// One project's share of the reserve, as admission sees it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Figure {
    pub project_id: String,
    /// The configured number.
    pub reserved: i64,
    /// `reserved`, never above the project's own limit, after the house clamp.
    pub cap: i64,
    pub held: i64,
    /// Slots still to be kept free for it: 0 without demand.
    pub unmet: i64,
    /// The house clamp took something off this project's reserve.
    pub clamped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Reserve {
    pub projects: Vec<Figure>,
    /// The reserves did not fit in the house and were truncated.
    pub clamped: bool,
}

impl Reserve {
    /// The slots to keep free from a request of `project_id`: everybody else's unmet reserve.
    pub fn blocked_for(&self, project_id: &str) -> i64 {
        self.projects
            .iter()
            .filter(|figure| figure.project_id != project_id)
            .fold(0, |sum, figure| sum.saturating_add(figure.unmet))
    }
}

/// Cap, clamp and unmet. All reserves together take at most `house_limit - 1`, handed out by
/// ascending `project_id`, so the house is never closed to everybody else.
pub fn compute(house_limit: i64, mut claimants: Vec<Claimant>) -> Reserve {
    claimants.sort_by(|a, b| a.project_id.cmp(&b.project_id));
    let mut remaining = house_limit.saturating_sub(1).max(0);
    let mut clamped = false;
    let projects = claimants
        .into_iter()
        .map(|claimant| {
            let wanted = claimant.reserved.min(claimant.slots_limit).max(0);
            let cap = wanted.min(remaining);
            remaining -= cap;
            clamped |= cap < wanted;
            let unmet = if claimant.demand || claimant.held > 0 {
                (cap - claimant.held).max(0)
            } else {
                0
            };
            Figure {
                project_id: claimant.project_id,
                reserved: claimant.reserved,
                cap,
                held: claimant.held,
                unmet,
                clamped: cap < wanted,
            }
        })
        .collect();
    Reserve { projects, clamped }
}

/// The reserve of every project that has one, read on the caller's connection (never the pool: the
/// caller may hold the only one, inside a write transaction). A failed read of the columns reserves
/// nothing.
pub async fn evaluate_on(conn: &mut SqliteConnection, house_limit: i64) -> sqlx::Result<Reserve> {
    let rows: Vec<(String, i64)> = match sqlx::query_as(
        "SELECT project_id, reserved_slots FROM autopilot_state
         WHERE reserved_slots > 0 ORDER BY project_id",
    )
    .fetch_all(&mut *conn)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not read the reserved slots; reading 0");
            Vec::new()
        }
    };

    let mut claimants = Vec::with_capacity(rows.len());
    for (project_id, reserved) in rows {
        let slots_limit = concurrency::slots_limit_on(conn, &project_id).await?;
        let held = concurrency::held_on(conn, &project_id).await?;
        let demand = demand(&project_id);
        claimants.push(Claimant {
            project_id,
            reserved,
            slots_limit,
            held,
            demand,
        });
    }

    let reserve = compute(house_limit, claimants);
    if CLAMPED.swap(reserve.clamped, Ordering::Relaxed) != reserve.clamped && reserve.clamped {
        tracing::warn!(
            house_limit,
            projects = ?reserve.projects,
            "reserved slots do not fit in the house and were truncated"
        );
    }
    Ok(reserve)
}

/// One reserved project as the status surfaces show it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Shown {
    /// The slots admission reserves: the configured number after the project limit and house clamp.
    pub slots: i64,
    pub gates: i64,
    pub held: i64,
    pub clamped: bool,
}

/// The `capacity` block of `tree_status` and of the autopilot state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Capacity {
    /// By project id.
    pub reserve: BTreeMap<String, Shown>,
}

/// The reserve of every project that has one, with the figures [`evaluate_on`] gives admission.
/// `None` when nothing is reserved. A failed read also shows nothing: it is a view, not a wall.
pub async fn capacity(pool: &SqlitePool) -> Option<Capacity> {
    let configured: Vec<Reservation> = reservations(pool)
        .await
        .into_iter()
        .filter(|row| row.reserved_slots > 0 || row.reserved_gates > 0)
        .collect();
    if configured.is_empty() {
        return None;
    }
    match shown(pool, configured).await {
        Ok(reserve) => Some(Capacity { reserve }),
        Err(error) => {
            tracing::warn!(%error, "could not show the reserved capacity");
            None
        }
    }
}

async fn shown(
    pool: &SqlitePool,
    configured: Vec<Reservation>,
) -> sqlx::Result<BTreeMap<String, Shown>> {
    let house_limit = concurrency::house_limit(pool).await?;
    let mut conn = pool.acquire().await?;
    let figures = evaluate_on(&mut conn, house_limit).await?.projects;

    let mut reserve = BTreeMap::new();
    for row in configured {
        let entry = match figures
            .iter()
            .find(|figure| figure.project_id == row.project_id)
        {
            Some(figure) => Shown {
                slots: figure.cap,
                gates: row.reserved_gates,
                held: figure.held,
                clamped: figure.clamped,
            },
            // Gates only: admission has no slot figure for it.
            None => Shown {
                gates: row.reserved_gates,
                held: concurrency::held_on(&mut conn, &row.project_id).await?,
                ..Shown::default()
            },
        };
        reserve.insert(row.project_id, entry);
    }
    Ok(reserve)
}

/// Why a reservation was not saved.
#[derive(Debug)]
pub enum SetError {
    Negative,
    /// The reserved slots of all projects would leave none of the configured house unreserved.
    OverHouse,
    NoSuchProject,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for SetError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// Saves a project's reservation.
///
/// The sum of `reserved_slots` must stay at or under the configured `max_concurrent_total - 1`: the
/// configured number, never the `auto` value, which floats. Saving 0 slots always passes, so a
/// reservation can be cleared after the house was lowered. One statement, so two writers cannot both
/// pass the sum. No row is invented for an unknown project.
pub async fn set(
    pool: &SqlitePool,
    project_id: &str,
    slots: i64,
    gates: i64,
) -> Result<(), SetError> {
    if slots < 0 || gates < 0 {
        return Err(SetError::Negative);
    }
    let written = sqlx::query(
        "UPDATE autopilot_state SET reserved_slots = ?1, reserved_gates = ?2
         WHERE project_id = ?3
           AND (?1 = 0
                OR ?1 + (SELECT COALESCE(SUM(reserved_slots), 0) FROM autopilot_state
                         WHERE project_id <> ?3)
                   <= COALESCE((SELECT max_concurrent_total FROM autopilot_global LIMIT 1), 1) - 1)",
    )
    .bind(slots)
    .bind(gates)
    .bind(project_id)
    .execute(pool)
    .await?
    .rows_affected();

    if written == 0 {
        let known: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM autopilot_state WHERE project_id = ?")
                .bind(project_id)
                .fetch_one(pool)
                .await?;
        return Err(if known == 0 {
            SetError::NoSuchProject
        } else {
            SetError::OverHouse
        });
    }
    tracing::info!(%project_id, slots, gates, "reserved capacity saved");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::concurrency::{ClaimOutcome, Class, NoRoom};
    use crate::execution::worktree::Owner;

    // `DEMAND` is shared by every test of the process, so each test names its own projects.

    async fn pool_with(house: i64, per_project: i64, reserves: &[(&str, i64)]) -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "UPDATE autopilot_global SET max_concurrent_slots = ?, max_concurrent_total = ?",
        )
        .bind(per_project)
        .bind(house)
        .execute(&pool)
        .await
        .unwrap();
        for (project_id, slots) in reserves {
            add_project(&pool, project_id, *slots).await;
        }
        pool
    }

    async fn add_project(pool: &SqlitePool, project_id: &str, reserved: i64) {
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, reserved_slots) VALUES (?, 'off', ?)",
        )
        .bind(project_id)
        .bind(reserved)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn claim(pool: &SqlitePool, project_id: &str, run: i64) -> ClaimOutcome {
        concurrency::claim(pool, project_id, Owner::Run(run))
            .await
            .unwrap()
    }

    async fn room(pool: &SqlitePool, project_id: &str) -> Option<NoRoom> {
        concurrency::room_for(pool, project_id).await.unwrap()
    }

    fn reserved(in_use: i64, house: i64) -> NoRoom {
        NoRoom::Reserved {
            reserved: 1,
            in_use,
            house,
        }
    }

    fn claimant(project_id: &str, reserved: i64) -> Claimant {
        Claimant {
            project_id: project_id.to_owned(),
            reserved,
            slots_limit: 3,
            held: 0,
            demand: true,
        }
    }

    #[tokio::test]
    async fn reserve_leaves_slots_free_for_the_reserved_project() {
        let pool = pool_with(2, 3, &[("rl-vip", 1)]).await;
        note_demand("rl-vip");

        assert!(matches!(
            claim(&pool, "rl-other", 1).await,
            ClaimOutcome::Claimed(_)
        ));
        assert_eq!(
            claim(&pool, "rl-other", 2).await,
            ClaimOutcome::Full(reserved(1, 2))
        );
        assert!(matches!(
            claim(&pool, "rl-vip", 3).await,
            ClaimOutcome::Claimed(_)
        ));
    }

    #[tokio::test]
    async fn reserve_does_not_block_the_reserved_project_itself() {
        let pool = pool_with(4, 3, &[("self-vip", 3)]).await;
        note_demand("self-vip");

        for run in 1..=3 {
            assert!(matches!(
                claim(&pool, "self-vip", run).await,
                ClaimOutcome::Claimed(_)
            ));
        }
    }

    #[tokio::test]
    async fn a_finish_request_ignores_other_projects_reserves() {
        let pool = pool_with(2, 3, &[("fin-vip", 1)]).await;
        note_demand("fin-vip");
        claim(&pool, "fin-other", 1).await;

        assert_eq!(room(&pool, "fin-other").await, Some(reserved(1, 2)));
        assert_eq!(
            concurrency::room_for_as(&pool, "fin-other", Class::Finish)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn reserve_is_held_only_while_the_project_has_demand() {
        let pool = pool_with(2, 3, &[("held-vip", 1)]).await;
        claim(&pool, "held-other", 1).await;

        assert_eq!(room(&pool, "held-other").await, None);

        note_demand_at(
            "held-vip",
            Instant::now()
                .checked_sub(DEMAND_TTL + Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        // A machine up for less than the TTL cannot place an instant that far back.
        if !demand("held-vip") {
            assert_eq!(room(&pool, "held-other").await, None);
        }

        note_demand("held-vip");
        assert_eq!(room(&pool, "held-other").await, Some(reserved(1, 2)));
    }

    #[tokio::test]
    async fn a_refused_request_registers_demand_so_the_first_start_after_idle_is_protected() {
        let pool = pool_with(2, 3, &[("ref-vip", 1)]).await;
        claim(&pool, "ref-other", 1).await;
        claim(&pool, "ref-other", 2).await;
        assert!(!demand("ref-vip"));

        assert_eq!(
            claim(&pool, "ref-vip", 3).await,
            ClaimOutcome::Full(NoRoom::House { limit: 2 })
        );
        concurrency::release(&pool, Owner::Run(2)).await.unwrap();

        assert_eq!(room(&pool, "ref-other").await, Some(reserved(1, 2)));
    }

    #[tokio::test]
    async fn an_idle_reserved_project_gets_its_slot_after_one_refused_retry() {
        let pool = pool_with(2, 3, &[("idle-vip", 1)]).await;
        claim(&pool, "idle-other", 1).await;
        claim(&pool, "idle-other", 2).await;
        assert!(matches!(
            claim(&pool, "idle-vip", 3).await,
            ClaimOutcome::Full(_)
        ));

        concurrency::release(&pool, Owner::Run(1)).await.unwrap();

        assert!(matches!(
            claim(&pool, "idle-other", 4).await,
            ClaimOutcome::Full(NoRoom::Reserved { .. })
        ));
        assert!(matches!(
            claim(&pool, "idle-vip", 3).await,
            ClaimOutcome::Claimed(_)
        ));
    }

    #[tokio::test]
    async fn reserve_is_capped_at_the_projects_own_slot_limit() {
        let pool = pool_with(5, 1, &[("cap-vip", 3)]).await;
        note_demand("cap-vip");

        let mut conn = pool.acquire().await.unwrap();
        let reserve = evaluate_on(&mut conn, 5).await.unwrap();

        assert_eq!(reserve.blocked_for("cap-other"), 1);
        assert!(!reserve.clamped, "the project limit is not the house clamp");
    }

    #[tokio::test]
    async fn reserve_sum_above_configured_floor_is_refused_when_saved() {
        let pool = pool_with(4, 3, &[("sum-a", 0), ("sum-b", 0)]).await;

        set(&pool, "sum-a", 2, 0).await.unwrap();
        assert!(matches!(
            set(&pool, "sum-b", 2, 0).await,
            Err(SetError::OverHouse)
        ));
        assert_eq!(reserved_slots(&pool, "sum-b").await, 0);
        set(&pool, "sum-b", 1, 0).await.unwrap();
        set(&pool, "sum-a", 2, 1).await.unwrap();
        assert!(matches!(
            set(&pool, "sum-a", -1, 0).await,
            Err(SetError::Negative)
        ));
    }

    #[tokio::test]
    async fn reserve_validation_uses_the_configured_floor_not_the_auto_value() {
        let pool = pool_with(1, 3, &[("floor-vip", 0)]).await;
        sqlx::query("UPDATE autopilot_global SET max_concurrent_total_mode = 'auto'")
            .execute(&pool)
            .await
            .unwrap();

        assert!(matches!(
            set(&pool, "floor-vip", 1, 0).await,
            Err(SetError::OverHouse)
        ));
        set(&pool, "floor-vip", 0, 2).await.unwrap();
    }

    #[test]
    fn reserve_sum_is_clamped_when_the_house_limit_drops() {
        let claimants = vec![claimant("a", 2), claimant("b", 2)];

        let roomy = compute(5, claimants.clone());
        assert_eq!((roomy.blocked_for("x"), roomy.clamped), (4, false));
        let tight = compute(3, claimants);
        assert_eq!((tight.blocked_for("x"), tight.clamped), (2, true));
    }

    #[test]
    fn reserve_is_zero_when_the_house_limit_is_one_or_less() {
        for house in [1, 0, -1] {
            let reserve = compute(house, vec![claimant("a", 2)]);
            assert_eq!((reserve.blocked_for("x"), reserve.clamped), (0, true));
        }
    }

    #[test]
    fn clamp_order_is_deterministic_by_project_id() {
        let forward = compute(4, vec![claimant("a", 2), claimant("b", 2)]);
        let backward = compute(4, vec![claimant("b", 2), claimant("a", 2)]);

        assert_eq!(forward, backward);
        let caps: Vec<i64> = forward.projects.iter().map(|figure| figure.cap).collect();
        assert_eq!(caps, [2, 1]);
    }

    #[tokio::test]
    async fn missing_autopilot_state_row_reads_zero_reserve() {
        let pool = crate::testdb::fresh_pool().await;

        assert_eq!(reserved_slots(&pool, "no-row").await, 0);
        assert!(reservations(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn admission_check_order_is_unchanged_without_a_reserve() {
        let pool = pool_with(2, 1, &[("order-vip", 1)]).await;
        note_demand("order-vip");
        claim(&pool, "order-other", 1).await;

        // The project's own wall keeps its text even when the reserve would refuse as well.
        assert_eq!(
            room(&pool, "order-other").await,
            Some(NoRoom::Project { limit: 1 })
        );
        claim(&pool, "order-vip", 2).await;
        assert_eq!(
            room(&pool, "order-other").await,
            Some(NoRoom::House { limit: 2 })
        );
    }

    #[tokio::test]
    async fn no_reserve_set_keeps_room_for_unchanged() {
        let pool = pool_with(2, 3, &[("none-vip", 0)]).await;
        note_demand("none-vip");
        claim(&pool, "none-other", 1).await;

        assert_eq!(room(&pool, "none-other").await, None);
        claim(&pool, "none-other", 2).await;
        assert_eq!(
            room(&pool, "none-other").await,
            Some(NoRoom::House { limit: 2 })
        );
    }

    #[test]
    fn no_room_reserved_is_copy_and_text_has_counts() {
        let full = NoRoom::Reserved {
            reserved: 2,
            in_use: 3,
            house: 5,
        };
        let copy = full;

        assert_eq!(copy, full);
        assert_eq!(
            full.reason(),
            "house capacity: 3 of 5 slots are in use and 2 are reserved for other projects"
        );
    }

    #[tokio::test]
    async fn reserved_columns_migration_defaults_to_zero() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('mig', 'off')")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            reservations(&pool).await,
            [Reservation {
                project_id: "mig".to_owned(),
                reserved_slots: 0,
                reserved_gates: 0,
            }]
        );
    }
}
