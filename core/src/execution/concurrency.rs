//! §spec trabalho-noturno-e-jobs-paralelos
//!
//! Numbered concurrency slots: what bounds how much autonomous work one project, and one machine,
//! may have in flight at once.
//!
//! The `INSERT` is the lock: the primary key `(project_id, slot)` decides a race, so claiming is an
//! `INSERT` at slot 0, then 1, up to the ceiling, and a loser loses on the key rather than on a
//! read. A count-then-insert transaction is deliberately not used, since it would move the
//! property out of the database and into every caller's discipline.
//!
//! Judges whether there is room to start, never what to start or when.

use crate::execution::worktree::Owner;
use crate::execution::{capacity_auto, capacity_reserve};
use sqlx::{SqliteConnection, SqlitePool};

/// Why there was no slot.
///
/// Kept apart because the remedies differ: wait for this project's own work, or for anybody's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoRoom {
    /// Every slot this PROJECT may hold is taken.
    Project { limit: i64 },
    /// The house is at its ceiling across all projects, even though this project has room of its own.
    House { limit: i64 },
    /// The daemon is draining for an update (`shutdown.rs`): nothing new may start, whatever the
    /// ceilings say. Not a wall to wait out by retrying in a loop; the daemon is about to exit.
    Draining,
    /// This node's central called its protocol outdated (`central/gate.rs`): no new work until a
    /// later push is accepted. The scheduler, jobs and resumes claim slots without HTTP, so the
    /// gate has to live here too.
    ProtocolOutdated,
    /// Another machine holds this project (`central/readonly.rs`): this one is read-only for it
    /// until the owner takes it back. The same reasoning as `ProtocolOutdated` puts it here.
    ReadOnlyNode,
    /// A slot may be free, but a conflict resolution or landing fix of this project was refused for
    /// want of one a moment ago: new starts wait so that the next freed slot reaches it (drain
    /// before fill). Expires on its own (`FINISHER_TTL`).
    FinishersWaiting,
    /// The free slots are kept for other projects that have demand (`capacity_reserve`).
    /// `reserved` is what they still hold back, `in_use` the slots taken in the house.
    Reserved {
        reserved: i64,
        in_use: i64,
        house: i64,
    },
}

/// What a request for a slot is for. A `Finish` completes work already done (a conflict resolution,
/// a landing fix) and only has to find a free slot; a `Start` begins new work and also yields to a
/// finisher that is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Finish,
    Start,
}

/// Project slots only a `Class::Finish` request may take, above the project's own limit. Finishing
/// work never waits behind new work, however long that runs. The house limit still binds: the
/// reserve lifts the per-project check, not the machine's ceiling.
pub(crate) const FINISH_RESERVE: i64 = 2;

/// The slots a request of `class` may hold beyond the project limit.
fn reserve_for(class: Class) -> i64 {
    match class {
        Class::Finish => FINISH_RESERVE,
        Class::Start => 0,
    }
}

/// How long a refused finisher keeps the project's new starts waiting without refusing again.
///
/// Three times the resolver's slowest retry cadence (`resolver::POLL_INTERVAL`, 60 s; its launch
/// look is every 5 s), so one missed pass does not reopen the door, and a finisher that gave up
/// stops holding the project within minutes.
const FINISHER_TTL: std::time::Duration = std::time::Duration::from_secs(180);

/// Project -> when a finisher was last refused for want of a slot. In memory only: a restart loses
/// it, and the next refusal writes it again within one retry period.
static FINISHERS: std::sync::Mutex<Option<std::collections::HashMap<String, std::time::Instant>>> =
    std::sync::Mutex::new(None);

/// Records that a `Finish` run of `project_id` was refused for want of room.
pub fn note_finisher_refused(project_id: &str) {
    note_finisher_refused_at(project_id, std::time::Instant::now());
}

/// [`note_finisher_refused`] at a given instant, so a test can place a refusal in the past.
pub fn note_finisher_refused_at(project_id: &str, at: std::time::Instant) {
    let mut guard = FINISHERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .get_or_insert_with(Default::default)
        .insert(project_id.to_owned(), at);
}

/// Whether a finisher of `project_id` was refused within `FINISHER_TTL` of `now`. A pure read: a
/// successful claim does not clear it, since with several finishers waiting one claim says nothing
/// about the rest, and the expiry covers them all.
pub fn finishers_waiting(project_id: &str) -> bool {
    finishers_waiting_at(project_id, std::time::Instant::now())
}

fn finishers_waiting_at(project_id: &str, now: std::time::Instant) -> bool {
    let guard = FINISHERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .as_ref()
        .and_then(|map| map.get(project_id))
        .is_some_and(|at| now.saturating_duration_since(*at) < FINISHER_TTL)
}

impl NoRoom {
    /// What to tell whoever asked. One sentence, and it names which wall was hit.
    pub fn reason(self) -> String {
        match self {
            Self::Project { limit } => {
                format!("this project already has {limit} piece(s) of work in flight")
            }
            Self::House { limit } => {
                format!("the machine already has {limit} piece(s) of work in flight")
            }
            Self::Draining => "the daemon is draining to install an update".to_owned(),
            Self::ProtocolOutdated => {
                "this node's protocol is outdated for its central; update NucleOS".to_owned()
            }
            Self::ReadOnlyNode => {
                "another machine holds this project, so this one is read-only for it".to_owned()
            }
            Self::FinishersWaiting => {
                "a conflict resolution or landing fix is waiting for a slot in this project"
                    .to_owned()
            }
            Self::Reserved {
                reserved,
                in_use,
                house,
            } => format!(
                "house capacity: {in_use} of {house} slots are in use and {reserved} are reserved \
                 for other projects"
            ),
        }
    }
}

/// How a claim ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed(i64),
    Full(NoRoom),
}

/// The ceiling a project falls back to when its configured one cannot be read.
///
/// One, failing closed (fewer in flight), and not a Rust restatement of the migration's default.
const UNREADABLE_CEILING: i64 = 1;

/// The effective per-project ceiling: the project's own override when set, otherwise the house
/// default.
///
/// Never `Option`: a concurrency ceiling has no "off", which would allow unbounded builds.
pub async fn slots_limit(pool: &SqlitePool, project_id: &str) -> sqlx::Result<i64> {
    slots_limit_on(&mut *pool.acquire().await?, project_id).await
}

pub(super) async fn slots_limit_on(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> sqlx::Result<i64> {
    let project_override: Option<(Option<i64>, String)> = sqlx::query_as(
        "SELECT max_concurrent_slots, max_concurrent_slots_mode FROM autopilot_state
         WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((Some(limit), mode)) = project_override {
        return Ok(in_mode(
            &capacity_auto::project_key(project_id),
            &mode,
            limit.max(1),
        ));
    }
    let global: Option<(Option<i64>, String)> = sqlx::query_as(
        "SELECT max_concurrent_slots, max_concurrent_slots_mode FROM autopilot_global LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(limit_in_mode(global, capacity_auto::SLOTS))
}

/// A configured number in its mode: `auto` floats it up from the configured floor
/// (`capacity_auto`); `fixed` keeps it.
fn in_mode(key: &str, mode: &str, fixed: i64) -> i64 {
    if mode == "auto" {
        capacity_auto::effective(key, fixed)
    } else {
        fixed
    }
}

/// An unreadable number stays `UNREADABLE_CEILING`, whatever its mode.
fn limit_in_mode(row: Option<(Option<i64>, String)>, key: &str) -> i64 {
    match row {
        Some((Some(limit), mode)) => in_mode(key, &mode, limit.max(1)),
        _ => UNREADABLE_CEILING,
    }
}

/// The ceiling across every project at once, so N projects cannot saturate the machine together.
pub async fn house_limit(pool: &SqlitePool) -> sqlx::Result<i64> {
    house_limit_on(&mut *pool.acquire().await?).await
}

async fn house_limit_on(conn: &mut SqliteConnection) -> sqlx::Result<i64> {
    let global: Option<(Option<i64>, String)> = sqlx::query_as(
        "SELECT max_concurrent_total, max_concurrent_total_mode FROM autopilot_global LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(limit_in_mode(global, capacity_auto::TOTAL))
}

/// How many slots are held right now, everywhere.
#[cfg(any(test, feature = "testkit"))]
pub async fn slots_in_flight(pool: &SqlitePool) -> sqlx::Result<i64> {
    slots_in_flight_on(&mut *pool.acquire().await?).await
}

async fn slots_in_flight_on(conn: &mut SqliteConnection) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM project_slots")
        .fetch_one(&mut *conn)
        .await
}

/// Takes a slot for `owner` in `project_id`, or says why it could not.
///
/// Idempotent per owner: one that already holds a slot gets the same number back, so retrying
/// paths do not leak. The house check is not atomic with the claim, and must not be made so: the
/// per-project number is held by the primary key, and two crossing claims cost one extra slot for
/// one tick.
pub async fn claim(
    pool: &SqlitePool,
    project_id: &str,
    owner: Owner,
) -> sqlx::Result<ClaimOutcome> {
    claim_as(pool, project_id, owner, Class::Start).await
}

/// [`claim`] for a request of the given [`Class`].
pub async fn claim_as(
    pool: &SqlitePool,
    project_id: &str,
    owner: Owner,
    class: Class,
) -> sqlx::Result<ClaimOutcome> {
    claim_on_as(&mut *pool.acquire().await?, project_id, owner, class).await
}

/// `claim` on a connection the caller holds, in practice an open write transaction.
///
/// For callers whose slot, row and tree must be one atomic write: `claim` on the pool would wait on
/// that transaction's write lock. A unique violation aborts only the statement, so the next number
/// is tried as in `claim`.
pub async fn claim_on(
    conn: &mut SqliteConnection,
    project_id: &str,
    owner: Owner,
) -> sqlx::Result<ClaimOutcome> {
    claim_on_as(conn, project_id, owner, Class::Start).await
}

/// [`claim_on`] for a request of the given [`Class`].
pub async fn claim_on_as(
    conn: &mut SqliteConnection,
    project_id: &str,
    owner: Owner,
    class: Class,
) -> sqlx::Result<ClaimOutcome> {
    if let Some(slot) = slot_of_on(conn, owner).await? {
        return Ok(ClaimOutcome::Claimed(slot));
    }

    if let Some(full) = room_for_on(conn, project_id, class).await? {
        capacity_reserve::note_demand_refused(project_id);
        return Ok(ClaimOutcome::Full(full));
    }

    let limit = slots_limit_on(conn, project_id).await? + reserve_for(class);
    let claimed_at = chrono::Utc::now().to_rfc3339();
    for slot in 0..limit {
        let attempt = sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(slot)
        .bind(owner.kind())
        .bind(owner.id())
        .bind(&claimed_at)
        .execute(&mut *conn)
        .await;

        match attempt {
            Ok(_) => return Ok(ClaimOutcome::Claimed(slot)),
            // Not an error: this is the race, lost, and the answer is to try the next number. Any
            // other database error is a real one and propagates.
            Err(error) if is_unique_violation(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    capacity_reserve::note_demand_refused(project_id);
    Ok(ClaimOutcome::Full(NoRoom::Project { limit }))
}

/// Whether a claim would find room, without taking anything.
///
/// Advisory: `claim` is the only authoritative answer. It exists so a refused job does not leave a
/// retired row behind each time a scheduler fires against a full project.
pub async fn room_for(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<NoRoom>> {
    room_for_as(pool, project_id, Class::Start).await
}

/// [`room_for`] for a request of the given [`Class`].
pub async fn room_for_as(
    pool: &SqlitePool,
    project_id: &str,
    class: Class,
) -> sqlx::Result<Option<NoRoom>> {
    let full = room_for_on(&mut *pool.acquire().await?, project_id, class).await?;
    if full.is_some() {
        capacity_reserve::note_demand_refused(project_id);
    }
    Ok(full)
}

async fn room_for_on(
    conn: &mut SqliteConnection,
    project_id: &str,
    class: Class,
) -> sqlx::Result<Option<NoRoom>> {
    // Before any count: a draining daemon has no room at all. `claim_on` reaches this only after
    // an owner that already holds a slot got its own back, so work in flight is never refused.
    if crate::shutdown::is_draining() {
        return Ok(Some(NoRoom::Draining));
    }
    if crate::central::gate::refusal_on(&mut *conn)
        .await?
        .is_some()
    {
        return Ok(Some(NoRoom::ProtocolOutdated));
    }
    if crate::central::readonly::refusal_on(&mut *conn, project_id)
        .await?
        .is_some()
    {
        return Ok(Some(NoRoom::ReadOnlyNode));
    }
    // Drain before fill: while a finisher waits, a freed slot is left for it, not taken by a start.
    if class == Class::Start && finishers_waiting(project_id) {
        return Ok(Some(NoRoom::FinishersWaiting));
    }
    let house = house_limit_on(conn).await?;
    let in_use = slots_in_flight_on(conn).await?;
    if in_use >= house {
        return Ok(Some(NoRoom::House { limit: house }));
    }
    let limit = slots_limit_on(conn, project_id).await? + reserve_for(class);
    if held_on(conn, project_id).await? >= limit {
        return Ok(Some(NoRoom::Project { limit }));
    }
    // Last, so the walls above keep their own texts. A finisher completes work already done and
    // ignores what is kept for others.
    if class == Class::Start {
        let reserve = capacity_reserve::evaluate_on(conn, house).await?;
        let reserved = reserve.blocked_for(project_id);
        if reserved > 0 && in_use.saturating_add(reserved) >= house {
            tracing::debug!(
                %project_id,
                projects = ?reserve.projects,
                clamped = reserve.clamped,
                "refused: the free slots are reserved for other projects"
            );
            return Ok(Some(NoRoom::Reserved {
                reserved,
                in_use,
                house,
            }));
        }
    }
    Ok(None)
}

/// How many slots `project_id` holds.
pub(super) async fn held_on(conn: &mut SqliteConnection, project_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM project_slots WHERE project_id = ?")
        .bind(project_id)
        .fetch_one(&mut *conn)
        .await
}

/// Gives the slot back. Idempotent — releasing what was never claimed is not an error, because the
/// endings that call this are many and some of them can run twice.
pub async fn release(pool: &SqlitePool, owner: Owner) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM project_slots WHERE owner_kind = ? AND owner_id = ?")
        .bind(owner.kind())
        .bind(owner.id())
        .execute(crate::storage::write_db(pool).pool())
        .await?;
    Ok(())
}

/// Which slot an owner holds, if any.
#[cfg(any(test, feature = "testkit"))]
pub async fn slot_of(pool: &SqlitePool, owner: Owner) -> sqlx::Result<Option<i64>> {
    slot_of_on(&mut *pool.acquire().await?, owner).await
}

async fn slot_of_on(conn: &mut SqliteConnection, owner: Owner) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar("SELECT slot FROM project_slots WHERE owner_kind = ? AND owner_id = ?")
        .bind(owner.kind())
        .bind(owner.id())
        .fetch_optional(&mut *conn)
        .await
}

/// The statuses that mean a run still holds its slot. Mirrors what
/// `one_open_worktree_run_per_project` covered, which is what this replaces.
///
/// Public because `runs::search` reads it, so an edit moves that filter and the sweep together.
pub const LIVE_RUN_STATUSES: [&str; 2] = ["running", "awaiting_approval"];

/// The ceiling of a listing filtered to live work, shared by both of them.
///
/// The count of live things is small in practice but not a hard invariant (the house check is
/// advisory), so the listing carries a number; 200 leaves wide slack.
pub const LIVE_LIST_LIMIT: i64 = 200;

/// Frees slots whose owner is no longer live, and reports how many.
///
/// A stranded owner silently lowers a project's ceiling. Runs at startup AFTER
/// `runs::reconcile_orphaned_runs` and `job::reconcile_orphaned_jobs`, before which a dead owner
/// still reads live and its slot would stay held.
pub async fn reconcile_orphaned_slots(pool: &SqlitePool) -> sqlx::Result<u64> {
    reconcile_orphaned_slots_at(pool, chrono::Utc::now()).await
}

/// [`reconcile_orphaned_slots`] at a given instant, the one clock the wave arm reads, taken as an
/// argument so a lease can be tested at its edge rather than by sleeping past it.
pub async fn reconcile_orphaned_slots_at(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<u64> {
    // Safe to retry: one DELETE of what is orphaned at the moment it runs.
    // On the write connection: a sweep waiting for SQLite's lock must not hold a shared one.
    let writer = crate::storage::write_db(pool);
    let swept = crate::storage::retry_write(|| {
        sqlx::query(ORPHANED_SLOTS_SQL)
            .bind(crate::execution::wave::cutoff(now))
            .execute(writer.pool())
    })
    .await?;
    Ok(swept.rows_affected())
}

/// Spelled out rather than assembled from `LIVE_RUN_STATUSES` and `job::LIVE_STATUSES`, because sqlx
/// refuses SQL built at runtime — the same trade `LIVE_JOBS_SQL` makes, and with the same guard:
/// `every_live_status_is_a_status_the_sweep_spares` compares this text against both constants, so
/// they cannot drift apart in silence.
///
/// An owner kind it does not know is left alone: a leaked slot lowers a ceiling, over-concurrency
/// is the failure to prevent. The item arm needs two conditions: its own status frees the slot
/// mid-job, its job's status frees it in the end. The wave arm judges a lease, not a status, bound
/// by `reconcile_orphaned_slots_at` as a Rust-computed cutoff. `gate_failed` is spared on purpose:
/// telling a retry-pending item from a finished one is `job::item_state_from`'s rule, and getting
/// it wrong deletes a tree under work that would continue.
const ORPHANED_SLOTS_SQL: &str = "DELETE FROM project_slots
     WHERE (owner_kind = 'run'
            AND NOT EXISTS (SELECT 1 FROM runs
                            WHERE runs.id = project_slots.owner_id
                              AND runs.status IN ('running','awaiting_approval')))
        OR (owner_kind = 'job'
            AND NOT EXISTS (SELECT 1 FROM jobs
                            WHERE jobs.id = project_slots.owner_id
                              AND jobs.status IN ('running','awaiting_approval','waiting')))
        OR (owner_kind = 'item'
            AND NOT EXISTS (SELECT 1 FROM job_nodes
                            JOIN jobs ON jobs.id = job_nodes.job_id
                            WHERE job_nodes.id = project_slots.owner_id
                              AND job_nodes.status IN ('pending','running','implemented','merging',
                                                       'conflicted','reverted','gate_failed')
                              AND jobs.status IN ('running','awaiting_approval','waiting')))
        OR (owner_kind = 'wave'
            AND NOT EXISTS (SELECT 1 FROM wave_workers
                            JOIN waves ON waves.id = wave_workers.wave_id
                            WHERE wave_workers.id = project_slots.owner_id
                              AND waves.released_at IS NULL
                              AND waves.renewed_at >= ?))";

/// One taken slot, with its owner.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct HeldSlot {
    pub project_id: String,
    pub slot: i64,
    /// `'run'`, `'job'`, `'item'` or `'wave'`. A `String` and not `Owner`, because this leaves over
    /// JSON and the consumer is an interface that only wants to know which tab to link to.
    pub owner_kind: String,
    pub owner_id: i64,
    pub claimed_at: String,
    /// The job an ITEM belongs to, and `None` for every other kind of owner. Joined here because
    /// an item's `owner_id` is a `job_nodes.id` no route lists.
    pub job_id: Option<i64>,
    /// Which item of that job this is, counting from zero. `None` for every other kind of owner.
    pub ordinal: Option<i64>,
    /// What that item is doing, so a screen can tell a busy slot from a stuck one. `None` for every
    /// other kind of owner.
    pub item_status: Option<String>,
    /// The wave a WAVE's worker belongs to, and `None` for every other kind of owner. Needed since
    /// a wave's `owner_id` is `wave_workers.id`, one per worker.
    pub wave_id: Option<i64>,
    /// When that wave last renewed its lease (`waves.renewed_at`); the slot lives until
    /// `wave::LEASE_SECONDS` after it. `None` for every other kind.
    pub lease_renewed_at: Option<String>,
}

/// Every slot taken right now, in project and number order.
///
/// The owner-kind predicate is in the `ON` clause, not a `WHERE`, which would turn the left join
/// into an inner one and drop every run's and job's slot.
pub async fn held_slots(pool: &SqlitePool) -> sqlx::Result<Vec<HeldSlot>> {
    sqlx::query_as(
        "SELECT project_slots.project_id, project_slots.slot, project_slots.owner_kind,
                project_slots.owner_id, project_slots.claimed_at,
                job_nodes.job_id AS job_id, job_nodes.ordinal AS ordinal,
                job_nodes.status AS item_status,
                wave_workers.wave_id AS wave_id, waves.renewed_at AS lease_renewed_at
         FROM project_slots
         LEFT JOIN job_nodes
           ON project_slots.owner_kind = 'item' AND job_nodes.id = project_slots.owner_id
         LEFT JOIN wave_workers
           ON project_slots.owner_kind = 'wave' AND wave_workers.id = project_slots.owner_id
         LEFT JOIN waves ON waves.id = wave_workers.wave_id
         ORDER BY project_slots.project_id, project_slots.slot",
    )
    .fetch_all(pool)
    .await
}

#[derive(Debug, serde::Serialize)]
pub struct HouseReadout {
    pub limit: i64,
    pub held: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct ProjectReadout {
    pub project_id: String,
    pub limit: i64,
    /// What this project keeps free from the others (`capacity_reserve`); 0 reserves nothing.
    pub reserved_slots: i64,
    pub reserved_gates: i64,
    pub slots: Vec<HeldSlot>,
    pub collision: crate::execution::collision::Collisions,
}

#[derive(Debug, serde::Serialize)]
pub struct Readout {
    pub house: HouseReadout,
    pub projects: Vec<ProjectReadout>,
}

/// How much fits, and what is inside it.
///
/// The project list is the union of the roster with the projects that hold slots, so a slot is
/// never invisible because its project left `autopilot_state`.
pub async fn readout(pool: &SqlitePool) -> sqlx::Result<Readout> {
    let held = held_slots(pool).await?;
    let roster: Vec<String> =
        sqlx::query_scalar("SELECT project_id FROM autopilot_state ORDER BY project_id")
            .fetch_all(pool)
            .await?;

    let mut ids: Vec<String> = roster;
    for slot in &held {
        if !ids.iter().any(|id| id == &slot.project_id) {
            ids.push(slot.project_id.clone());
        }
    }
    ids.sort();

    let reservations = capacity_reserve::reservations(pool).await;
    let mut projects = Vec::with_capacity(ids.len());
    for project_id in ids {
        let limit = slots_limit(pool, &project_id).await?;
        let slots = held
            .iter()
            .filter(|slot| slot.project_id == project_id)
            .cloned()
            .collect();
        // No `?`. Collision is a best-effort warning and this route is the fleet's authority: a
        // malformed row or a locked table must not take the capacity, the cards and the start-a-job
        // action down with it. A failure degrades to `not measured`, which the screen already knows
        // how to draw — the same posture `measure` takes on the write side.
        let collision = match crate::execution::collision::for_project(pool, &project_id).await {
            Ok(collision) => collision,
            Err(error) => {
                tracing::warn!(%project_id, %error, "could not read the collision state");
                crate::execution::collision::Collisions::unmeasured()
            }
        };
        let (reserved_slots, reserved_gates) = reservations
            .iter()
            .find(|reservation| reservation.project_id == project_id)
            .map_or((0, 0), |found| (found.reserved_slots, found.reserved_gates));
        projects.push(ProjectReadout {
            project_id,
            limit,
            reserved_slots,
            reserved_gates,
            slots,
            collision,
        });
    }

    Ok(Readout {
        house: HouseReadout {
            limit: house_limit(pool).await?,
            // `held.len()` and not `slots_in_flight(pool)`: counting the reading just made is what
            // stops the total and the sum of the columns from disagreeing because of a write
            // landing between two queries.
            held: held.len() as i64,
        },
        projects,
    })
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|database_error| database_error.is_unique_violation())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    /// The daemon's "pool timed out" reproduced: while another connection holds SQLite's write
    /// lock, more background writers than the shared pool has connections must leave every one of
    /// those connections free. Writing on the shared pool, they each held one while waiting for the
    /// lock, and a plain read waited behind them.
    #[tokio::test]
    async fn writers_waiting_for_the_lock_hold_no_shared_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contention.db");
        let pool = crate::storage::open_split_for_test(&path, std::time::Duration::from_secs(60))
            .await
            .unwrap();
        let other = crate::storage::open_background(&path).await.unwrap();
        let lock = other.begin_with("BEGIN IMMEDIATE").await.unwrap();

        let writers: Vec<_> = (0..i64::from(crate::storage::POOL_MAX_CONNECTIONS) + 4)
            .map(|_| {
                let pool = pool.clone();
                tokio::spawn(async move { reconcile_orphaned_slots(&pool).await })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let held = pool.size() as usize - pool.num_idle();
        let read =
            tokio::time::timeout(std::time::Duration::from_secs(2), slots_limit(&pool, "p")).await;

        lock.rollback().await.unwrap();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        assert_eq!(held, 0, "waiting writers hold shared connections");
        read.expect("a read waited behind the writers").unwrap();
        other.close().await;
        crate::storage::close_pools(&pool).await;
    }

    /// A fresh install has room for a job and two of its items, with no setting
    /// touched.
    #[tokio::test]
    async fn a_fresh_install_has_room_for_a_job_and_two_of_its_items() {
        let pool = test_pool().await;

        assert_eq!(
            slots_limit(&pool, "project-a").await.unwrap(),
            3,
            "one integration tree plus two items"
        );
        assert_eq!(
            house_limit(&pool).await.unwrap(),
            4,
            "one project running a team, and a second getting on with something"
        );
    }

    async fn set_limits(pool: &SqlitePool, per_project: i64, house: i64) {
        sqlx::query(
            "UPDATE autopilot_global SET max_concurrent_slots = ?, max_concurrent_total = ?",
        )
        .bind(per_project)
        .bind(house)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_run(pool: &SqlitePool, project_id: &str, status: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES (?, 'a prompt', ?, 'worktree', '2026-08-08T00:00:00Z')",
        )
        .bind(project_id)
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// is part of it. Rolled back, nothing is held; inside, it is the same claim (idempotent per
    /// owner, refusing a full project) and never asks the pool for a second connection while the
    /// first holds the lock. The test pool has one connection, so a second request would hang.
    #[tokio::test]
    async fn a_claim_on_a_transaction_is_undone_with_it() {
        let pool = test_pool().await;
        set_limits(&pool, 1, 4).await;
        let run = seed_run(&pool, "project-a", "running").await;
        {
            let mut tx = pool.begin().await.unwrap();
            assert_eq!(
                claim_on(&mut tx, "project-a", Owner::Run(run))
                    .await
                    .unwrap(),
                ClaimOutcome::Claimed(0)
            );
            assert_eq!(
                claim_on(&mut tx, "project-a", Owner::Run(run))
                    .await
                    .unwrap(),
                ClaimOutcome::Claimed(0),
                "idempotent per owner"
            );
            assert_eq!(
                claim_on(&mut tx, "project-a", Owner::Run(run + 1))
                    .await
                    .unwrap(),
                ClaimOutcome::Full(NoRoom::Project { limit: 1 })
            );
        }
        assert_eq!(
            slots_in_flight(&pool).await.unwrap(),
            0,
            "dropped, so rolled back"
        );
    }

    async fn seed_job(pool: &SqlitePool, project_id: &str, status: &str) -> i64 {
        sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
             VALUES (?, 'C:/somewhere', ?, 5, '2026-08-08T00:00:00Z')",
        )
        .bind(project_id)
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// A slot held by an item carries the job it is a step of, and the ones held by anything else
    /// carry nothing.
    #[tokio::test]
    async fn a_slot_held_by_an_item_says_which_job_and_which_item_it_is() {
        let pool = test_pool().await;
        let job = seed_job(&pool, "project-a", "running").await;
        let item: i64 = sqlx::query_scalar(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status)
             VALUES (?, 'implement', 2, 'an item', 'running') RETURNING id",
        )
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
        claim(&pool, "project-a", Owner::Job(job)).await.unwrap();
        claim(&pool, "project-a", Owner::Item(item)).await.unwrap();

        let held = held_slots(&pool).await.unwrap();

        let of_item = held
            .iter()
            .find(|slot| slot.owner_kind == "item")
            .expect("the item's slot is in the readout");
        assert_eq!(of_item.job_id, Some(job));
        assert_eq!(
            of_item.ordinal,
            Some(2),
            "counting from zero, as the row does"
        );
        assert_eq!(
            of_item.item_status.as_deref(),
            Some("running"),
            "a slot is held from the claim until the item is terminal, so what it is DOING is the \
             difference between a slot that is busy and one that is stuck"
        );

        let of_job = held
            .iter()
            .find(|slot| slot.owner_kind == "job")
            .expect("the job's slot did not survive the join");
        assert_eq!(of_job.job_id, None, "a job is not a step of anything");
        assert_eq!(of_job.ordinal, None);
        assert_eq!(of_job.item_status, None);
    }

    /// A wave's slot says which wave it is and when that wave last renewed its lease.
    #[tokio::test]
    async fn a_slot_held_by_a_wave_says_which_wave_and_when_its_lease_was_renewed() {
        let pool = test_pool().await;
        set_limits(&pool, 5, 9).await;
        let renewed = chrono::DateTime::parse_from_rfc3339("2026-09-29T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // Wave 1 gets two workers first, so the worker we claim for has a different
        // number from its wave: a join that read `owner_id` for the wave could not pass.
        let first = seed_wave_worker(&pool, renewed, false).await;
        sqlx::query(
            "INSERT INTO wave_workers (wave_id) SELECT wave_id FROM wave_workers WHERE id = ?",
        )
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
        let worker = seed_wave_worker(&pool, renewed, false).await;
        let wave: i64 = sqlx::query_scalar("SELECT wave_id FROM wave_workers WHERE id = ?")
            .bind(worker)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_ne!(wave, worker, "the fixture must tell a wave from its worker");
        let job = seed_job(&pool, "project-a", "running").await;
        claim(&pool, "project-a", Owner::Wave(worker))
            .await
            .unwrap();
        claim(&pool, "project-a", Owner::Job(job)).await.unwrap();

        let held = held_slots(&pool).await.unwrap();

        let of_wave = held
            .iter()
            .find(|slot| slot.owner_kind == "wave")
            .expect("the wave's slot is in the readout");
        assert_eq!(of_wave.wave_id, Some(wave));
        assert_eq!(
            of_wave.lease_renewed_at.as_deref(),
            Some(crate::execution::wave::stamp(renewed).as_str())
        );
        let of_job = held
            .iter()
            .find(|slot| slot.owner_kind == "job")
            .expect("the job's slot did not survive the joins");
        assert_eq!(of_job.wave_id, None, "a job is not a worker of anything");
        assert_eq!(of_job.lease_renewed_at, None);
    }

    /// The numbers start at zero and go up, which is the whole mechanism: the second claimant does
    /// not fail, it takes the next number.
    #[tokio::test]
    async fn slots_are_handed_out_in_order_from_zero() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;

        assert_eq!(
            claim(&pool, "project-a", Owner::Run(1)).await.unwrap(),
            ClaimOutcome::Claimed(0)
        );
        assert_eq!(
            claim(&pool, "project-a", Owner::Run(2)).await.unwrap(),
            ClaimOutcome::Claimed(1)
        );
    }

    /// A full project is a refusal, not an error. The caller turns this into the same 409 the old
    /// unique index produced, and an `Err` here would become a 500 instead.
    #[tokio::test]
    async fn a_project_at_its_ceiling_is_refused_rather_than_failing() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        claim(&pool, "project-a", Owner::Run(1)).await.unwrap();
        claim(&pool, "project-a", Owner::Run(2)).await.unwrap();

        assert_eq!(
            claim(&pool, "project-a", Owner::Run(3)).await.unwrap(),
            ClaimOutcome::Full(NoRoom::Project { limit: 2 })
        );
    }

    /// Numbers are reused. Without this a long-lived project reaches its ceiling having never had
    /// two things in flight at once — the count would be of everything it had ever run.
    #[tokio::test]
    async fn a_released_number_is_handed_out_again() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        claim(&pool, "project-a", Owner::Run(1)).await.unwrap();
        claim(&pool, "project-a", Owner::Run(2)).await.unwrap();

        release(&pool, Owner::Run(1)).await.unwrap();

        assert_eq!(
            claim(&pool, "project-a", Owner::Run(3)).await.unwrap(),
            ClaimOutcome::Claimed(0)
        );
    }

    /// The two ceilings answer different questions, so a project with room of its own can still be
    /// refused — and is told which wall it hit.
    #[tokio::test]
    async fn the_house_ceiling_refuses_a_project_that_still_has_room() {
        let pool = test_pool().await;
        set_limits(&pool, 5, 2).await;
        claim(&pool, "project-a", Owner::Run(1)).await.unwrap();
        claim(&pool, "project-b", Owner::Run(2)).await.unwrap();

        assert_eq!(
            claim(&pool, "project-a", Owner::Run(3)).await.unwrap(),
            ClaimOutcome::Full(NoRoom::House { limit: 2 })
        );
    }

    /// Runs and jobs share the table on purpose. They consume the same machine and the same quota,
    /// and a ceiling that counted only one of the two kinds is not a ceiling.
    #[tokio::test]
    async fn a_job_and_a_run_of_one_project_take_different_slots() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;

        assert_eq!(
            claim(&pool, "project-a", Owner::Job(1)).await.unwrap(),
            ClaimOutcome::Claimed(0)
        );
        assert_eq!(
            claim(&pool, "project-a", Owner::Run(1)).await.unwrap(),
            ClaimOutcome::Claimed(1)
        );
    }

    /// A job id and a run id come from different sequences and collide constantly. Keying releases
    /// on the id alone would have one kind free the other's slot.
    #[tokio::test]
    async fn releasing_a_run_leaves_the_job_of_the_same_number_alone() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        claim(&pool, "project-a", Owner::Job(7)).await.unwrap();
        claim(&pool, "project-a", Owner::Run(7)).await.unwrap();

        release(&pool, Owner::Run(7)).await.unwrap();

        assert_eq!(slot_of(&pool, Owner::Job(7)).await.unwrap(), Some(0));
        assert_eq!(slot_of(&pool, Owner::Run(7)).await.unwrap(), None);
    }

    /// Claiming twice for the same owner returns the slot it already has. The callers retry, and
    /// without this each retry would leak a number until the next restart.
    #[tokio::test]
    async fn claiming_twice_for_one_owner_gives_back_the_same_slot() {
        let pool = test_pool().await;
        set_limits(&pool, 3, 9).await;
        claim(&pool, "project-a", Owner::Job(1)).await.unwrap();

        assert_eq!(
            claim(&pool, "project-a", Owner::Job(1)).await.unwrap(),
            ClaimOutcome::Claimed(0)
        );
        assert_eq!(slots_in_flight(&pool).await.unwrap(), 1);
    }

    /// Releasing something that holds nothing is not an error: the endings that call it are many,
    /// and some of them can run twice.
    #[tokio::test]
    async fn releasing_a_slot_nobody_holds_is_not_an_error() {
        let pool = test_pool().await;

        release(&pool, Owner::Run(404)).await.unwrap();

        assert_eq!(slots_in_flight(&pool).await.unwrap(), 0);
    }

    /// The sweep frees what died and spares what did not — the whole of it, because a sweep that
    /// took a live owner's slot would put two workers in one number.
    #[tokio::test]
    async fn the_sweep_frees_dead_owners_and_spares_live_ones() {
        let pool = test_pool().await;
        set_limits(&pool, 5, 9).await;
        let live_run = seed_run(&pool, "project-a", "running").await;
        let dead_run = seed_run(&pool, "project-a", "interrupted").await;
        let live_job = seed_job(&pool, "project-a", "running").await;
        let dead_job = seed_job(&pool, "project-b", "completed").await;
        for owner in [
            Owner::Run(live_run),
            Owner::Run(dead_run),
            Owner::Job(live_job),
            Owner::Job(dead_job),
        ] {
            let project = if owner == Owner::Job(dead_job) {
                "project-b"
            } else {
                "project-a"
            };
            claim(&pool, project, owner).await.unwrap();
        }

        assert_eq!(reconcile_orphaned_slots(&pool).await.unwrap(), 2);

        assert!(
            slot_of(&pool, Owner::Run(live_run))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            slot_of(&pool, Owner::Job(live_job))
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(slot_of(&pool, Owner::Run(dead_run)).await.unwrap(), None);
        assert_eq!(slot_of(&pool, Owner::Job(dead_job)).await.unwrap(), None);
    }

    /// A slot whose owner row is gone entirely is swept too. A deleted run cannot be checked for
    /// liveness, and leaving it would hold a number nothing will ever release.
    #[tokio::test]
    async fn a_slot_whose_owner_no_longer_exists_is_swept() {
        let pool = test_pool().await;
        set_limits(&pool, 5, 9).await;
        claim(&pool, "project-a", Owner::Run(9_999)).await.unwrap();

        assert_eq!(reconcile_orphaned_slots(&pool).await.unwrap(), 1);
    }

    /// An item's slot is freed on TWO conditions, and the test walks both because either alone is a
    /// defect with a different shape.
    #[tokio::test]
    async fn an_items_slot_is_freed_by_its_own_ending_or_by_its_jobs() {
        async fn seed(pool: &SqlitePool, job_status: &str, item_status: &str) -> i64 {
            let job_id = sqlx::query(
                "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
                 VALUES ('project-a', '/repo', ?, 5, '2026-01-01T00:00:00Z')",
            )
            .bind(job_status)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status)
                 VALUES (?, 'implement', 0, 'an item', ?)",
            )
            .bind(job_id)
            .bind(item_status)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
        }

        for (job_status, item_status, survives) in [
            ("running", "running", true),
            ("running", "gate_failed", true),
            ("running", "passed", false),
            ("running", "orphaned", false),
            ("completed", "running", false),
            ("completed", "gate_failed", false),
        ] {
            let pool = test_pool().await;
            set_limits(&pool, 5, 9).await;
            let item_id = seed(&pool, job_status, item_status).await;
            claim(&pool, "project-a", Owner::Item(item_id))
                .await
                .unwrap();

            reconcile_orphaned_slots(&pool).await.unwrap();

            assert_eq!(
                slot_of(&pool, Owner::Item(item_id))
                    .await
                    .unwrap()
                    .is_some(),
                survives,
                "job `{job_status}` with item `{item_status}`"
            );
        }
    }

    /// The guard on the hand-written SQL: every status either constant calls live must appear in the
    /// sweep's spare-list, or a restart would free a slot out from under something still working.
    #[test]
    fn every_live_status_is_a_status_the_sweep_spares() {
        for status in LIVE_RUN_STATUSES {
            assert!(
                ORPHANED_SLOTS_SQL.contains(&format!("'{status}'")),
                "the sweep does not spare live run status `{status}`"
            );
        }
        for status in crate::execution::job::LIVE_STATUSES {
            assert!(
                ORPHANED_SLOTS_SQL.contains(&format!("'{status}'")),
                "the sweep does not spare live job status `{status}`"
            );
        }
        for status in crate::execution::job::LIVE_ITEM_STATUSES {
            assert!(
                ORPHANED_SLOTS_SQL.contains(&format!("'{status}'")),
                "the sweep does not spare live item status `{status}`"
            );
        }
        // And the other direction, which is the one that leaks: a status the sweep spares but no
        // pass drives is a slot held forever by a job nothing will ever move.
        let spared = ORPHANED_SLOTS_SQL
            .split('\'')
            .skip(1)
            .step_by(2)
            .filter(|token| !token.is_empty())
            .count();
        assert_eq!(
            spared,
            LIVE_RUN_STATUSES.len()
                + crate::execution::job::LIVE_STATUSES.len() * 2
                + crate::execution::job::LIVE_ITEM_STATUSES.len()
                + 4,
            "the sweep spares a status nothing drives, or names an owner kind it cannot judge"
        );
    }

    /// An unreadable ceiling is one, not two. Failing closed for a concurrency limit means fewer in
    /// flight, and one is exactly the behaviour this module replaces.
    #[tokio::test]
    async fn a_ceiling_that_cannot_be_read_is_one() {
        let pool = test_pool().await;
        sqlx::query("UPDATE autopilot_global SET max_concurrent_slots = NULL")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(slots_limit(&pool, "project-a").await.unwrap(), 1);
    }

    /// A project override beats the house default, which is the only reason it exists.
    #[tokio::test]
    async fn a_projects_own_ceiling_beats_the_default() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, max_concurrent_slots)
             VALUES ('project-a', 'off', 4)",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(slots_limit(&pool, "project-a").await.unwrap(), 4);
        assert_eq!(slots_limit(&pool, "project-b").await.unwrap(), 2);
    }

    /// The primary key is the lock. Stated as a test because everything else in this module rests on
    /// it: if `(project_id, slot)` stopped being unique, `claim` would hand the same number to two
    /// owners and every ceiling above would be decorative.
    #[tokio::test]
    async fn the_table_is_keyed_on_the_project_and_the_number() {
        let pool = test_pool().await;
        let sql: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'project_slots'")
                .fetch_one(&pool)
                .await
                .unwrap();

        assert!(
            sql.contains("PRIMARY KEY (project_id, slot)"),
            "project_slots is not keyed on (project_id, slot): {sql}"
        );
    }

    async fn seed_project(pool: &SqlitePool, project_id: &str) {
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES (?, 'active')")
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The roster, not the slots table. A quiet project has to keep its column: `project_slots`
    /// only has rows for slots that were taken, and a column that comes and goes would make the
    /// layout jump every night that ends.
    #[tokio::test]
    async fn the_readout_enumerates_the_roster_including_a_project_holding_nothing() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        seed_project(&pool, "project-a").await;
        seed_project(&pool, "project-quiet").await;
        let job = seed_job(&pool, "project-a", "running").await;
        claim(&pool, "project-a", Owner::Job(job)).await.unwrap();

        let readout = readout(&pool).await.unwrap();

        let ids: Vec<&str> = readout
            .projects
            .iter()
            .map(|project| project.project_id.as_str())
            .collect();
        assert_eq!(ids, ["project-a", "project-quiet"]);
        let quiet = &readout.projects[1];
        assert_eq!(quiet.limit, 2);
        assert!(quiet.slots.is_empty());
    }

    /// An autonomous worktree run holds a slot too. A reading that counted only jobs would say
    /// `0/2` about a project that is going to refuse the next job — and the screen would offer
    /// *New job* against a guaranteed 409.
    #[tokio::test]
    async fn a_project_with_a_worktree_run_reports_honest_capacity() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        seed_project(&pool, "project-a").await;
        let run = seed_run(&pool, "project-a", "running").await;
        claim(&pool, "project-a", Owner::Run(run)).await.unwrap();

        let readout = readout(&pool).await.unwrap();

        let project = &readout.projects[0];
        // `1/2` is two numbers, and the denominator is half the honesty: without this line the
        // test passes with `slots_limit` wired up wrongly in `readout`.
        assert_eq!(project.slots.len(), 1);
        assert_eq!(project.limit, 2);
        assert_eq!(project.slots[0].owner_kind, "run");
        assert_eq!(project.slots[0].owner_id, run);
        assert_eq!(readout.house.held, 1);
    }

    /// A slot whose project is not on the roster still counts. Capacity never lies, even when the
    /// description fails — and an invisible slot would be capacity vanishing in silence.
    #[tokio::test]
    async fn a_slot_for_a_project_outside_the_roster_still_gets_a_column() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        let run = seed_run(&pool, "project-ghost", "running").await;
        claim(&pool, "project-ghost", Owner::Run(run))
            .await
            .unwrap();

        let readout = readout(&pool).await.unwrap();

        assert_eq!(readout.projects.len(), 1);
        assert_eq!(readout.projects[0].project_id, "project-ghost");
        assert_eq!(readout.projects[0].slots.len(), 1);
    }

    /// The unreadable ceiling is one, and it is tested here rather than over HTTP:
    /// `UNREADABLE_CEILING` is private, and the `1` that comes out is indistinguishable from a
    /// ceiling configured to 1 when seen from outside.
    #[tokio::test]
    async fn a_ceiling_that_cannot_be_read_reaches_the_readout_as_one() {
        let pool = test_pool().await;
        seed_project(&pool, "project-a").await;
        sqlx::query(
            "UPDATE autopilot_global SET max_concurrent_slots = NULL, max_concurrent_total = NULL",
        )
        .execute(&pool)
        .await
        .unwrap();

        let readout = readout(&pool).await.unwrap();

        assert_eq!(readout.house.limit, UNREADABLE_CEILING);
        assert_eq!(readout.projects[0].limit, UNREADABLE_CEILING);
    }

    /// A refusal long enough ago to be past `FINISHER_TTL`.
    fn long_ago() -> std::time::Instant {
        std::time::Instant::now()
            .checked_sub(FINISHER_TTL + std::time::Duration::from_secs(1))
            .expect("the machine has been up longer than the TTL")
    }

    /// Once a finisher was refused, a start is held even with a slot free and a finisher is not.
    /// Fails on the old code: there is no class and no registry, so a free slot always answers
    /// `None`.
    #[tokio::test]
    async fn a_waiting_finisher_holds_starts_but_not_finishers_with_slots_free() {
        let pool = test_pool().await;
        set_limits(&pool, 3, 9).await;
        let project = "finisher-free-slots";
        assert_eq!(
            room_for_as(&pool, project, Class::Start).await.unwrap(),
            None
        );

        note_finisher_refused(project);

        assert_eq!(
            room_for_as(&pool, project, Class::Start).await.unwrap(),
            Some(NoRoom::FinishersWaiting)
        );
        assert_eq!(
            room_for_as(&pool, project, Class::Finish).await.unwrap(),
            None
        );
        assert_eq!(
            room_for(&pool, project).await.unwrap(),
            Some(NoRoom::FinishersWaiting),
            "the plain `room_for` is a start"
        );
    }

    /// The scenario of the stuck landings: the project is full, the resolver is refused, one slot
    /// frees and a new start must not be the one to take it.
    #[tokio::test]
    async fn the_slot_that_frees_goes_to_the_finisher_and_not_to_a_start() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 9).await;
        let project = "finisher-drain";
        claim(&pool, project, Owner::Run(1)).await.unwrap();
        claim(&pool, project, Owner::Run(2)).await.unwrap();
        note_finisher_refused(project);

        release(&pool, Owner::Run(1)).await.unwrap();

        assert_eq!(
            claim_as(&pool, project, Owner::Run(4), Class::Start)
                .await
                .unwrap(),
            ClaimOutcome::Full(NoRoom::FinishersWaiting)
        );
        assert_eq!(
            claim_as(&pool, project, Owner::Run(3), Class::Finish)
                .await
                .unwrap(),
            ClaimOutcome::Claimed(0)
        );
    }

    /// The hold is a lease, not a flag: a finisher that stopped asking stops holding the project.
    #[tokio::test]
    async fn a_refusal_older_than_the_ttl_no_longer_holds_starts() {
        let pool = test_pool().await;
        set_limits(&pool, 3, 9).await;
        let project = "finisher-ttl";

        note_finisher_refused_at(project, long_ago());

        assert_eq!(
            room_for_as(&pool, project, Class::Start).await.unwrap(),
            None
        );
        assert!(!finishers_waiting(project));

        let at = std::time::Instant::now();
        note_finisher_refused_at(project, at);
        let second = std::time::Duration::from_secs(1);
        assert!(finishers_waiting_at(project, at + FINISHER_TTL - second));
        assert!(!finishers_waiting_at(project, at + FINISHER_TTL));
    }

    /// One project's waiting finisher says nothing about another's.
    #[tokio::test]
    async fn a_waiting_finisher_holds_only_its_own_project() {
        let pool = test_pool().await;
        set_limits(&pool, 3, 9).await;

        note_finisher_refused("finisher-iso-a");

        assert_eq!(
            room_for_as(&pool, "finisher-iso-a", Class::Start)
                .await
                .unwrap(),
            Some(NoRoom::FinishersWaiting)
        );
        assert_eq!(
            room_for_as(&pool, "finisher-iso-b", Class::Start)
                .await
                .unwrap(),
            None
        );
    }

    /// A claim does not clear the hold: with three finishers waiting, the first one through says
    /// nothing about the other two, and only the expiry lets starts back in.
    #[tokio::test]
    async fn one_finisher_getting_through_does_not_reopen_the_project_to_starts() {
        let pool = test_pool().await;
        set_limits(&pool, 3, 9).await;
        let project = "finisher-three";
        for owner in 1..=3 {
            claim(&pool, project, Owner::Run(owner)).await.unwrap();
        }
        for _ in 11..=13 {
            note_finisher_refused(project);
        }

        release(&pool, Owner::Run(1)).await.unwrap();
        assert_eq!(
            claim_as(&pool, project, Owner::Run(11), Class::Finish)
                .await
                .unwrap(),
            ClaimOutcome::Claimed(0)
        );
        release(&pool, Owner::Run(2)).await.unwrap();

        assert_eq!(
            claim_as(&pool, project, Owner::Run(20), Class::Start)
                .await
                .unwrap(),
            ClaimOutcome::Full(NoRoom::FinishersWaiting),
            "a slot is free, and two finishers are still waiting for it"
        );

        note_finisher_refused_at(project, long_ago());
        assert_eq!(
            claim_as(&pool, project, Owner::Run(20), Class::Start)
                .await
                .unwrap(),
            ClaimOutcome::Claimed(1)
        );
    }

    /// A project full of new work still has room for finishing work, up to the reserve.
    #[tokio::test]
    async fn the_finish_reserve_admits_a_finisher_to_a_project_full_of_starts() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 20).await;
        let project = "reserve-admits";
        for owner in 1..=2 {
            claim(&pool, project, Owner::Run(owner)).await.unwrap();
        }

        assert_eq!(
            claim_as(&pool, project, Owner::Run(3), Class::Start)
                .await
                .unwrap(),
            ClaimOutcome::Full(NoRoom::Project { limit: 2 })
        );
        assert_eq!(
            claim_as(&pool, project, Owner::Run(4), Class::Finish)
                .await
                .unwrap(),
            ClaimOutcome::Claimed(2)
        );
        assert_eq!(
            claim_as(&pool, project, Owner::Run(5), Class::Finish)
                .await
                .unwrap(),
            ClaimOutcome::Claimed(3)
        );
    }

    /// The reserve is bounded: past the project limit plus the reserve, a finisher waits too.
    #[tokio::test]
    async fn a_finisher_beyond_the_project_limit_and_reserve_is_refused() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 20).await;
        let project = "reserve-bounded";
        for owner in 1..=(2 + FINISH_RESERVE) {
            assert!(matches!(
                claim_as(&pool, project, Owner::Run(owner), Class::Finish)
                    .await
                    .unwrap(),
                ClaimOutcome::Claimed(_)
            ));
        }

        assert_eq!(
            claim_as(&pool, project, Owner::Run(99), Class::Finish)
                .await
                .unwrap(),
            ClaimOutcome::Full(NoRoom::Project {
                limit: 2 + FINISH_RESERVE
            })
        );
    }

    /// The reserve lifts the project check only; a full house refuses a finisher as well.
    #[tokio::test]
    async fn the_house_limit_still_refuses_a_finisher() {
        let pool = test_pool().await;
        set_limits(&pool, 2, 2).await;
        let project = "reserve-house";
        for owner in 1..=2 {
            claim(&pool, project, Owner::Run(owner)).await.unwrap();
        }

        assert_eq!(
            claim_as(&pool, project, Owner::Run(3), Class::Finish)
                .await
                .unwrap(),
            ClaimOutcome::Full(NoRoom::House { limit: 2 })
        );
    }

    /// A wave may own slots but never a daemon worktree, and the schema holds that rule rather than
    /// every caller's memory.
    #[tokio::test]
    async fn a_wave_owns_slots_and_never_a_daemon_worktree() {
        let pool = test_pool().await;
        assert_eq!(Owner::Wave(7).kind(), "wave");

        let insert = |kind: &'static str| {
            sqlx::query(
                "INSERT INTO worktrees
                     (owner_kind, owner_id, project_id, project_root, path, branch, created_at)
                 VALUES (?, 7, 'project-a', 'C:/somewhere', 'C:/somewhere/x-7', 'nucleos/x-7',
                         '2026-09-24T00:00:00Z')",
            )
            .bind(kind)
        };
        insert("item")
            .execute(&pool)
            .await
            .expect("the row is well formed");
        assert!(
            insert("wave").execute(&pool).await.is_err(),
            "the worktrees CHECK must refuse a wave"
        );
    }

    /// A wave's worker, written by hand: the lease row, then the worker that holds the slot.
    async fn seed_wave_worker(
        pool: &SqlitePool,
        renewed_at: chrono::DateTime<chrono::Utc>,
        released: bool,
    ) -> i64 {
        let at = crate::execution::wave::stamp(renewed_at);
        let wave_id =
            sqlx::query("INSERT INTO waves (created_at, renewed_at, released_at) VALUES (?, ?, ?)")
                .bind(&at)
                .bind(&at)
                .bind(released.then(|| at.clone()))
                .execute(pool)
                .await
                .unwrap()
                .last_insert_rowid();
        sqlx::query("INSERT INTO wave_workers (wave_id) VALUES (?)")
            .bind(wave_id)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    /// A wave's slot lives exactly as long as its lease, and not a sweep longer.
    #[tokio::test]
    async fn a_waves_slot_lives_as_long_as_its_lease() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-24T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let seconds = chrono::Duration::seconds;
        let lease = crate::execution::wave::LEASE_SECONDS;

        // (renewed this long ago, released, survives the sweep)
        let cases = [
            (seconds(0), false, true),
            (seconds(lease), false, true),
            (seconds(lease + 1), false, false),
            (seconds(0), true, false),
        ];
        for (ago, released, survives) in cases {
            let pool = test_pool().await;
            set_limits(&pool, 5, 9).await;
            let worker = seed_wave_worker(&pool, now - ago, released).await;
            claim(&pool, "project-a", Owner::Wave(worker))
                .await
                .unwrap();

            reconcile_orphaned_slots_at(&pool, now).await.unwrap();

            assert_eq!(
                slot_of(&pool, Owner::Wave(worker)).await.unwrap().is_some(),
                survives,
                "renewed {ago} ago, released: {released}"
            );
        }
    }

    /// A worker the daemon has no row for holds a slot nothing can renew, since nothing can renew a
    /// lease that is not there.
    #[tokio::test]
    async fn a_wave_slot_with_no_worker_row_is_swept() {
        let pool = test_pool().await;
        claim(&pool, "project-a", Owner::Wave(9_999)).await.unwrap();

        assert_eq!(reconcile_orphaned_slots(&pool).await.unwrap(), 1);
    }
}
