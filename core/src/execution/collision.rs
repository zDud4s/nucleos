//! §spec trabalho-noturno-e-jobs-paralelos
//!
//! Two live worktrees of one project touching the same files.
//!
//! Apart from `concurrency.rs`: that is an invariant on how much work fits, this is a best-effort
//! warning with three states. Two sources, never merged: the declared one (`job_nodes.files`) is
//! intent and arrives in time to stop; the observed one is fact and arrives after work has started.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The pair `worktrees` and `project_slots` use to name an owner.
///
/// `kind` is a `String`, not an `Owner`, so the JSON consumer need not know the internal enum.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct OwnerRef {
    pub kind: String,
    pub id: i64,
}

/// A coincidence between two trees, and the paths where it happens.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Overlap {
    pub a: OwnerRef,
    pub b: OwnerRef,
    pub paths: Vec<String>,
}

/// The three states, and the third exists so the second is never said in vain: `clean` must never
/// be said without having measured, as in `gate.rs`'s failed versus never measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Collide,
    Clean,
    NotMeasured,
}

/// One source, with a state of its own. The two answer independently and are **not** collapsed into
/// one: a project whose slots are all runs has the declared source in `not_measured` and the
/// observed one with a real answer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Source {
    pub state: State,
    pub overlaps: Vec<Overlap>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Collisions {
    pub declared: Source,
    pub observed: Source,
}

impl Collisions {
    /// What is said when the question could not be asked. Never `Clean`.
    pub fn unmeasured() -> Self {
        let unmeasured = || Source {
            state: State::NotMeasured,
            overlaps: Vec::new(),
        };
        Self {
            declared: unmeasured(),
            observed: unmeasured(),
        }
    }
}

/// PURE: every pair of trees sharing at least one path.
///
/// Stable order, since the screen repaints every 3 seconds. Quadratic in the number of trees,
/// which the per-project ceiling (2 by default) keeps small.
pub fn overlaps(sets: &[(OwnerRef, BTreeSet<String>)]) -> Vec<Overlap> {
    let mut found = Vec::new();
    for (index, (a, left)) in sets.iter().enumerate() {
        for (b, right) in sets.iter().skip(index + 1) {
            let paths: Vec<String> = left.intersection(right).cloned().collect();
            if !paths.is_empty() {
                found.push(Overlap {
                    a: a.clone(),
                    b: b.clone(),
                    paths,
                });
            }
        }
    }
    found
}

/// PURE: the predicted warning, minus what the observed one already says.
///
/// A path both sources name is one event, and the stronger (observed) source wins. The subtraction
/// is per PAIR: a path shared by 1 and 2 says nothing about 1 and 3.
pub fn only_predicted(declared: Vec<Overlap>, observed: &[Overlap]) -> Vec<Overlap> {
    declared
        .into_iter()
        .filter_map(|mut overlap| {
            if let Some(confirmed) = observed
                .iter()
                .find(|other| other.a == overlap.a && other.b == overlap.b)
            {
                overlap.paths.retain(|path| !confirmed.paths.contains(path));
            }
            (!overlap.paths.is_empty()).then_some(overlap)
        })
        .collect()
}

/// How many worktrees one tick measures.
///
/// The house ceiling bounds slots, not `worktrees` rows. It truncates by starvation, not deferral:
/// the stable order means a tree that does not fit is never measured, and its project reads
/// `not_measured`. The budget is shared between projects via `fair_share`.
const MEASURE_CAP: usize = 16;

/// How long a tick gives the whole pass: a third of the 30 second tick, so a hung git cannot stall
/// the tick that drives jobs.
const MEASURE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(sqlx::FromRow)]
struct LiveTree {
    owner_kind: String,
    owner_id: i64,
    project_id: String,
    path: String,
    base_sha: Option<String>,
    /// Whether the owner may still be writing to the tree. A live owner's tree is measured every
    /// pass; only a finished owner's tree may be skipped on an unchanged fingerprint.
    live: bool,
}

/// PURE: the trees one pass takes, at most `cap`, dealt one per project in turn.
///
/// Each project's queue keeps its order, so it loses its tail to the cap, never an arbitrary subset.
fn fair_share(trees: Vec<LiveTree>, cap: usize) -> Vec<LiveTree> {
    let mut by_project: BTreeMap<String, VecDeque<LiveTree>> = BTreeMap::new();
    for tree in trees {
        by_project
            .entry(tree.project_id.clone())
            .or_default()
            .push_back(tree);
    }

    let mut taken = Vec::new();
    // One round per lap: every project hands over its next tree, until the cap is full or nobody
    // has one left. `dealt` is what ends the loop when the cap is larger than the fleet.
    loop {
        let mut dealt = false;
        for queue in by_project.values_mut() {
            if taken.len() == cap {
                return taken;
            }
            if let Some(tree) = queue.pop_front() {
                taken.push(tree);
                dealt = true;
            }
        }
        if !dealt {
            return taken;
        }
    }
}

/// The longest a stored measurement is trusted without looking again.
///
/// The fingerprint is cheap and blind to edits in a subdirectory, so this ceiling bounds that
/// staleness.
const REMEASURE_AFTER: std::time::Duration = std::time::Duration::from_secs(5 * 60);

use std::time::Instant;

mod pace;

/// A cheap summary of "has this worktree changed since I last measured it".
///
/// The path is part of it so a recycled `(owner_kind, owner_id)` is never mistaken for the tree
/// that was measured.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    path: String,
    base_sha: String,
    index: (std::time::SystemTime, u64),
    head: std::time::SystemTime,
    root: std::time::SystemTime,
}

type FingerprintCache = std::collections::HashMap<(String, i64), (Fingerprint, Instant)>;

/// Process-level, keyed by owner. Lost on restart, which only costs one measuring pass.
fn fingerprint_cache() -> &'static std::sync::Mutex<FingerprintCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<FingerprintCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The git directory of a worktree: `<path>/.git` is a directory for a main checkout and a file
/// reading `gitdir: <dir>` for a linked worktree.
fn resolve_gitdir(worktree: &std::path::Path) -> Option<std::path::PathBuf> {
    let dot_git = worktree.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let dir = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    let dir = std::path::Path::new(dir);
    Some(if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        worktree.join(dir)
    })
}

/// BLOCKING: `None` when any stat fails, which the caller reads as "measure, to be safe".
fn fingerprint(worktree: &std::path::Path, base_sha: &str) -> Option<Fingerprint> {
    let gitdir = resolve_gitdir(worktree)?;
    let index = std::fs::metadata(gitdir.join("index")).ok()?;
    let head = std::fs::metadata(gitdir.join("HEAD")).ok()?;
    let root = std::fs::metadata(worktree).ok()?;
    Some(Fingerprint {
        path: worktree.to_string_lossy().into_owned(),
        base_sha: base_sha.to_string(),
        index: (index.modified().ok()?, index.len()),
        head: head.modified().ok()?,
        root: root.modified().ok()?,
    })
}

/// PURE: whether a tree has to be measured again: nothing remembered, no fingerprint, a changed
/// one, or a memory older than `REMEASURE_AFTER`. The pass itself uses `pace::due`, which also knows
/// the shorter live ceiling.
#[cfg(test)]
fn needs_measure(
    prev: Option<&(Fingerprint, Instant)>,
    now_fp: Option<&Fingerprint>,
    now: Instant,
) -> bool {
    match (prev, now_fp) {
        (Some((old, at)), Some(new)) => {
            old != new || now.saturating_duration_since(*at) >= REMEASURE_AFTER
        }
        _ => true,
    }
}

/// Trees measured at once. A pass runs a `git` per tree, and right after a restart every tree is
/// due, so they take turns instead of starting together.
const MEASURE_CONCURRENCY: usize = 4;

/// [`tokio::task::spawn_blocking`] that waits for a turn on `gate` before it starts.
fn spawn_gated<R: Send + 'static>(
    gate: &std::sync::Arc<tokio::sync::Semaphore>,
    work: impl FnOnce() -> R + Send + 'static,
) -> tokio::task::JoinHandle<R> {
    let gate = gate.clone();
    tokio::spawn(async move {
        let turn = gate.acquire_owned().await;
        let running = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        });
        match running.await {
            Ok(output) => output,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    })
}

/// Measures every live worktree and stores the result. Called by the job tick.
///
/// A tree with an unchanged fingerprint keeps its row and spawns no `git`. Nothing propagates an
/// error, since a warning must not stop the tick; an unmeasured tree has no row and reads
/// `not_measured`.
pub async fn measure(pool: &sqlx::SqlitePool) {
    let trees: Vec<LiveTree> = match sqlx::query_as(
        "SELECT w.owner_kind, w.owner_id, w.project_id, w.path, w.base_sha,
                CASE w.owner_kind
                  WHEN 'run' THEN NOT EXISTS (
                    SELECT 1 FROM runs r WHERE r.id = w.owner_id
                      AND r.status IN ('completed','failed','cancelled','timed_out',
                                       'interrupted','superseded'))
                  WHEN 'job' THEN NOT EXISTS (
                    SELECT 1 FROM jobs j WHERE j.id = w.owner_id
                      AND j.status IN ('completed','failed','gate_failed','gate_errored',
                                       'expired','stopped','cancelled','interrupted'))
                  WHEN 'item' THEN NOT EXISTS (
                    SELECT 1 FROM job_nodes i JOIN jobs j ON j.id = i.job_id
                     WHERE i.id = w.owner_id
                      AND j.status IN ('completed','failed','gate_failed','gate_errored',
                                       'expired','stopped','cancelled','interrupted'))
                  ELSE 1
                END AS live
         FROM worktrees w WHERE w.removed_at IS NULL
         ORDER BY w.project_id, w.owner_kind, w.owner_id",
    )
    .fetch_all(pool)
    .await
    {
        Ok(trees) => trees,
        Err(error) => {
            tracing::warn!(%error, "could not list live worktrees to measure");
            return;
        }
    };

    // Counted AFTER the filter, so the warning does not fire about trees that were never
    // candidates: one without a `base_sha` goes unmeasured for want of a base, not for truncation.
    let candidates: Vec<LiveTree> = trees
        .into_iter()
        .filter(|tree| tree.base_sha.is_some())
        .collect();
    let candidate_count = candidates.len();

    // One blocking batch of stats decides which trees are due: an unchanged HEAD + index skips a
    // tree (live or not, by its own ceiling), and a tree whose last measurement is still running
    // is not launched again. Skipped trees do not spend the cap.
    let now = Instant::now();
    let checked = tokio::task::spawn_blocking(move || {
        candidates
            .into_iter()
            .filter(|tree| !pace::InFlight::is_running(&(tree.owner_kind.clone(), tree.owner_id)))
            .filter_map(|tree| {
                let key = (tree.owner_kind.clone(), tree.owner_id);
                let base = tree.base_sha.clone().expect("filtered to Some above");
                let now_fp = fingerprint(std::path::Path::new(&tree.path), &base);
                let cache = fingerprint_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                pace::due(cache.get(&key), now_fp.as_ref(), tree.live, now)
                    .then_some((tree, now_fp))
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let (due_trees, due_fps): (Vec<LiveTree>, Vec<Option<Fingerprint>>) =
        checked.into_iter().unzip();
    let mut fps: std::collections::HashMap<(String, i64), Option<Fingerprint>> = due_trees
        .iter()
        .map(|t| (t.owner_kind.clone(), t.owner_id))
        .zip(due_fps)
        .collect();

    // The rotation moves the start each pass, so a fleet over the cap is measured in turns.
    let measurable = fair_share(pace::rotate(due_trees, pace::cursor()), MEASURE_CAP);
    pace::advance(measurable.len());
    if candidate_count > measurable.len() {
        tracing::warn!(
            candidates = candidate_count,
            measuring = measurable.len(),
            "more measurable worktrees than one pass takes; the rest stay not measured"
        );
    }

    // All spawned first, drained after: this overlaps the `git` invocations, up to
    // `MEASURE_CONCURRENCY` at once, without needing `futures`, which is not a dependency of this
    // crate.
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(MEASURE_CONCURRENCY));
    let mut pending = Vec::with_capacity(measurable.len());
    for tree in measurable {
        let path = std::path::PathBuf::from(&tree.path);
        let base = tree.base_sha.clone().expect("filtered to Some above");
        let key = (tree.owner_kind.clone(), tree.owner_id);
        let now_fp = fps.remove(&key).flatten();
        let Some(claim) = pace::InFlight::claim(&key) else {
            continue;
        };
        // The claim lives as long as the blocking `git` does, not as long as the pass: a pass that
        // times out detaches this work, and the next pass must see it still running.
        let handle = spawn_gated(&gate, move || {
            let _claim = claim;
            (now_fp, Some(crate::inspect::changed_paths(&path, &base)))
        });
        pending.push((tree, handle));
    }

    let drain = async {
        for (tree, handle) in pending {
            let owner = (tree.owner_kind.clone(), tree.owner_id);
            match handle.await {
                // Unchanged since the last successful measurement: the stored row is left as-is.
                Ok((_, None)) => {}
                Ok((now_fp, Some(Ok(paths)))) => match store(pool, &tree, &paths).await {
                    // Remembered only after the row is stored: a fingerprint without its row
                    // would skip a tree that has no answer on record.
                    Ok(()) => {
                        let mut cache = fingerprint_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        match now_fp {
                            Some(fp) => {
                                cache.insert(owner, (fp, Instant::now()));
                            }
                            None => {
                                cache.remove(&owner);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(?owner, %error, "could not store a collision measurement");
                    }
                },
                // A git that refused, or a thread that panicked. In both cases the previous answer
                // stops being worth anything: keeping it would let a measurement no longer being
                // taken carry on saying `clean`.
                _ => {
                    fingerprint_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&owner);
                    if let Err(error) = forget(pool, &tree.owner_kind, tree.owner_id).await {
                        tracing::warn!(?owner, %error, "could not clear a stale measurement");
                    }
                }
            }
        }
    };

    if tokio::time::timeout(MEASURE_BUDGET, drain).await.is_err() {
        // The ones never drained keep their previous answer, which is the last true thing observed
        // about those trees until the next pass. The tick waits no longer than this. Dropping the
        // future DETACHES the remaining `JoinHandle`s rather than cancelling them, so a git hung
        // inside `inspect::run_git` keeps its blocking thread and is relaunched every tick.
        tracing::warn!("the collision measuring pass ran out of time");
    }
}

async fn store(pool: &sqlx::SqlitePool, tree: &LiveTree, paths: &[String]) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO worktree_touched_paths
             (owner_kind, owner_id, project_id, paths, measured_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (owner_kind, owner_id)
         DO UPDATE SET project_id = excluded.project_id,
                       paths = excluded.paths,
                       measured_at = excluded.measured_at",
    )
    .bind(&tree.owner_kind)
    .bind(tree.owner_id)
    .bind(&tree.project_id)
    .bind(serde_json::to_string(paths).unwrap_or_else(|_| "[]".to_string()))
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(crate::storage::write_db(pool).pool())
    .await?;
    Ok(())
}

/// Erases an owner's measurement. Public because `worktree::mark_removed` calls it: a tree that has
/// left the disk contributes nothing, and its row would describe something that no longer exists.
pub async fn forget(pool: &sqlx::SqlitePool, owner_kind: &str, owner_id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM worktree_touched_paths WHERE owner_kind = ? AND owner_id = ?")
        .bind(owner_kind)
        .bind(owner_id)
        .execute(crate::storage::write_db(pool).pool())
        .await?;
    Ok(())
}

/// Both sources, for one project.
///
/// The order of work is: gather the observed sets, cross them, drop the pairs that are one item
/// beside its own job, gather the predicted ones, cross those, and **subtract the observed from the
/// predicted** — because a path both name is one event, not two.
///
/// The subtraction only lands because the two sources name owners the same way: an item of a job a
/// team directs is `item:<id>` on both sides. While the predicted source collapsed a job's items
/// into `job:<id>` and the observed one measured their checkouts separately, no pair ever matched
/// and every shared path was reported twice, once per source.
///
/// **The declared source's `Clean` is about JOB worktrees, not about the whole project.** A project
/// with one job (which declared files) and one live run reads `declared: clean`, even though the
/// run was never consulted — because a run has no items and so declares nothing, leaving no
/// declaration of its to collide with. This is intended, but worth saying because the word
/// `clean` in that table speaks of "every live worktree" and here it is only the ones that can
/// declare.
pub async fn for_project(pool: &sqlx::SqlitePool, project_id: &str) -> sqlx::Result<Collisions> {
    let (measured, observed_complete) = observed_sets(pool, project_id).await?;
    let observed = between_strangers(overlaps(&measured), &item_families(pool, project_id).await?);

    let (predicted, anybody_declared) = declared_sets(pool, project_id).await?;
    let declared = only_predicted(overlaps(&predicted), &observed);

    Ok(Collisions {
        declared: Source {
            // `not_measured` on the declared source means one thing only: no live worktree of this
            // project declared any files. That includes every project whose slots are runs, which
            // have no items. It does not contaminate the observed source. `clean` here also covers
            // every predicted path being confirmed by the observed source, which wins.
            state: source_state(&declared, anybody_declared),
            overlaps: declared,
        },
        observed: Source {
            state: source_state(&observed, observed_complete),
            overlaps: observed,
        },
    })
}

/// PURE: drops the pairs that are one piece of work seen twice rather than two racing.
///
/// `changed_paths` measures `base..HEAD`, so once an item's branch merges its paths appear on the
/// job's tree too, and every merged item would collide with its own job. The pair `(item, item)`
/// still shows a real clash. Observed only: the predicted source names an item OR its job.
fn between_strangers(found: Vec<Overlap>, family: &BTreeMap<i64, i64>) -> Vec<Overlap> {
    let same_family = |item: &OwnerRef, job: &OwnerRef| {
        item.kind == "item" && job.kind == "job" && family.get(&item.id) == Some(&job.id)
    };
    found
        .into_iter()
        .filter(|overlap| {
            !same_family(&overlap.a, &overlap.b) && !same_family(&overlap.b, &overlap.a)
        })
        .collect()
}

/// Which job each live item tree belongs to, read through `worktrees` so it is bounded by the live
/// trees rather than every item ever.
async fn item_families(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<BTreeMap<i64, i64>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT job_nodes.id, job_nodes.job_id
         FROM job_nodes
         JOIN worktrees ON worktrees.owner_kind = 'item' AND worktrees.owner_id = job_nodes.id
         WHERE worktrees.project_id = ? AND worktrees.removed_at IS NULL",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// A collision that was found is true even when the measurement is incomplete — what incompleteness
/// forbids is saying `clean`, not saying `collide`.
fn source_state(found: &[Overlap], complete: bool) -> State {
    if !found.is_empty() {
        State::Collide
    } else if complete {
        State::Clean
    } else {
        State::NotMeasured
    }
}

/// The observed sets, and whether they are complete.
///
/// Complete means every live worktree has a row later than the tree's birth, and its JSON parses;
/// each failure is a way of not having measured, never `clean`. Age is not one. One unmeasurable
/// tree (such as one with `base_sha = NULL`) puts its whole project into `not_measured`.
async fn observed_sets(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<(Vec<(OwnerRef, BTreeSet<String>)>, bool)> {
    let live: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT owner_kind, owner_id, created_at
         FROM worktrees WHERE project_id = ? AND removed_at IS NULL
         ORDER BY owner_kind, owner_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    let measured: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT owner_kind, owner_id, paths, measured_at
         FROM worktree_touched_paths WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let by_owner: BTreeMap<(String, i64), (String, String)> = measured
        .into_iter()
        .map(|(kind, id, paths, at)| ((kind, id), (paths, at)))
        .collect();

    let mut sets = Vec::new();
    let mut complete = true;
    for (kind, id, born) in live {
        let usable = by_owner
            .get(&(kind.clone(), id))
            .and_then(|(paths, at)| {
                // Identity, not freshness: a measurement predating the tree describes a different
                // tree that happened to reuse the id. Age on its own disqualifies nothing.
                let measured_at = chrono::DateTime::parse_from_rfc3339(at).ok()?;
                let born_at = chrono::DateTime::parse_from_rfc3339(&born).ok()?;
                (measured_at >= born_at).then_some(paths)
            })
            // Malformed reads as absent, never as an empty set.
            .and_then(|paths| serde_json::from_str::<Vec<String>>(paths).ok());

        match usable {
            Some(paths) => sets.push((
                OwnerRef { kind, id },
                paths.into_iter().collect::<BTreeSet<String>>(),
            )),
            None => complete = false,
        }
    }
    Ok((sets, complete))
}

/// The predicted sets, and whether anybody predicted anything.
///
/// Joined at read time, found through `'job'` worktrees (a run declares nothing; NULL `files` is
/// the ordinary case). In a team-directed job the owner is the ITEM, so sibling items of one job
/// can collide; otherwise it is the JOB. Found through the job's tree so an item that has not
/// started, when its declaration is worth most, still counts.
///
/// A negative list rather than `IN ('pending','running')`, so an unknown status counts as
/// `Pending` as `item_state_from` does; a positive list could turn a real `Collide` into `Clean`.
async fn declared_sets(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> sqlx::Result<(Vec<(OwnerRef, BTreeSet<String>)>, bool)> {
    let rows: Vec<(i64, i64, Option<String>, Option<String>)> = sqlx::query_as(DECLARED_SETS_SQL)
        .bind(project_id)
        .fetch_all(pool)
        .await?;

    let mut by_owner: BTreeMap<OwnerRef, BTreeSet<String>> = BTreeMap::new();
    let mut anybody = false;
    for (job_id, item_id, team_id, files) in rows {
        // A team is what makes the siblings separable, because it is what gives each of them a
        // checkout. Without one they share the job's, and two entries would claim two units of
        // work where the disk holds one.
        let owner = match team_id {
            Some(_) => OwnerRef {
                kind: "item".to_string(),
                id: item_id,
            },
            None => OwnerRef {
                kind: "job".to_string(),
                id: job_id,
            },
        };
        let entry = by_owner.entry(owner).or_default();
        let Some(files) = files else { continue };
        let Ok(paths) = serde_json::from_str::<Vec<String>>(&files) else {
            continue;
        };
        if !paths.is_empty() {
            anybody = true;
        }
        entry.extend(paths);
    }

    Ok((by_owner.into_iter().collect(), anybody))
}

/// The states that **leave** the predicted set; whatever is left goes in.
///
/// Mirrors the explicit arms of `item_state_from` minus `"running"`, written by hand because sqlx
/// refuses runtime SQL; a drift guard compares them. `merging`, `conflicted` and `reverted` leave
/// because they own a live checkout the observed source measures directly; `orphaned`,
/// `superseded` and `revert_failed` never write again. Dropping a state is the unsafe direction
/// (a `Collide` could become `Clean`), safe only for these.
const DECLARED_SETS_SQL: &str = "SELECT worktrees.owner_id, job_nodes.id, jobs.team_id,
            job_nodes.files
     FROM worktrees
     JOIN job_nodes ON job_nodes.job_id = worktrees.owner_id
     JOIN jobs ON jobs.id = job_nodes.job_id
     WHERE worktrees.project_id = ?
       AND worktrees.removed_at IS NULL
       AND worktrees.owner_kind = 'job'
       AND job_nodes.status NOT IN ('implemented','passed','failed','cancelled',
                                    'gate_failed','gate_errored','skipped',
                                    'merging','conflicted','reverted','orphaned',
                                    'superseded','revert_failed')
     ORDER BY worktrees.owner_id, job_nodes.id";

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gated_work_never_runs_more_at_once_than_the_gate_allows() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let running = std::sync::Arc::new(AtomicUsize::new(0));
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (running, peak) = (running.clone(), peak.clone());
                spawn_gated(&gate, move || {
                    peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for handle in handles {
            handle.await.unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= 2);
    }

    fn owner(kind: &str, id: i64) -> OwnerRef {
        OwnerRef {
            kind: kind.to_string(),
            id,
        }
    }

    fn set(paths: &[&str]) -> std::collections::BTreeSet<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    async fn seed_worktree_row(
        pool: &sqlx::SqlitePool,
        kind: &str,
        id: i64,
        project_id: &str,
        path: &std::path::Path,
        base_sha: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO worktrees
             (owner_kind, owner_id, project_id, project_root, path, branch, base_sha, created_at)
             VALUES (?, ?, ?, ?, ?, 'nucleos/x', ?, '2026-01-01T00:00:00Z')",
        )
        .bind(kind)
        .bind(id)
        .bind(project_id)
        .bind(path.to_string_lossy().into_owned())
        .bind(path.to_string_lossy().into_owned())
        .bind(base_sha)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_measurement(
        pool: &sqlx::SqlitePool,
        kind: &str,
        id: i64,
        project_id: &str,
        paths: &[&str],
    ) {
        seed_measurement_at(
            pool,
            kind,
            id,
            project_id,
            paths,
            &chrono::Utc::now().to_rfc3339(),
        )
        .await;
    }

    /// The same, with the time of one's choosing — which is what the staleness tests need.
    async fn seed_measurement_at(
        pool: &sqlx::SqlitePool,
        kind: &str,
        id: i64,
        project_id: &str,
        paths: &[&str],
        measured_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO worktree_touched_paths (owner_kind, owner_id, project_id, paths, measured_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(id)
        .bind(project_id)
        .bind(serde_json::to_string(paths).unwrap())
        .bind(measured_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A job with an **explicit** id, unlike `concurrency.rs`'s `seed_job` which returns one: the
    /// tests here pin ids 1 and 2 so they line up with the `worktrees` rows.
    async fn seed_job_row(pool: &sqlx::SqlitePool, id: i64, project_id: &str) {
        seed_directed_job_row(pool, id, project_id, None).await;
    }

    /// The same, with a team directing it — which is what decides whether its items declare
    /// separately or as one.
    async fn seed_directed_job_row(
        pool: &sqlx::SqlitePool,
        id: i64,
        project_id: &str,
        team_id: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO jobs (id, project_id, project_root, status, max_items, created_at, team_id)
             VALUES (?, ?, 'C:/somewhere', 'running', 5, '2026-08-08T00:00:00Z', ?)",
        )
        .bind(id)
        .bind(project_id)
        .bind(team_id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A team a job can name. Not ceremony: `storage.rs` runs with `foreign_keys` on, so a job
    /// cannot name a team out of thin air, nor a team a director.
    async fn seed_team(pool: &sqlx::SqlitePool, id: &str) {
        let now = "2026-08-08T00:00:00Z";
        let director = format!("{id}-director");
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities,
                                 created_at, updated_at)
             VALUES (?, 'Dir', 'directing', 'lead', 'claude', '[]', ?, ?)",
        )
        .bind(&director)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel,
                                created_at, updated_at)
             VALUES (?, 'Crew', 'ship it', ?, 3, 2, ?, ?)",
        )
        .bind(id)
        .bind(&director)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }

    /// `files` is a JSON array, or `NULL` — which is the ordinary case, not the exception. Returns
    /// the item's id, because that is what an item of a team's job is named by from here on.
    async fn seed_item(
        pool: &sqlx::SqlitePool,
        job_id: i64,
        ordinal: i64,
        status: &str,
        files: Option<&[&str]>,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, files)
             VALUES (?, 'implement', ?, 'an item', ?, ?)",
        )
        .bind(job_id)
        .bind(ordinal)
        .bind(status)
        .bind(files.map(|paths| serde_json::to_string(paths).unwrap()))
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// A worktree marked `removed_at` stops contributing — and the row goes with it, rather than
    /// staying behind to describe a tree that is no longer on disk.
    #[tokio::test]
    async fn marking_a_worktree_removed_takes_its_measurement_with_it() {
        let db = crate::storage::TempDb::new().await;
        seed_measurement(&db.pool, "job", 1, "project-a", &["a.rs"]).await;

        crate::execution::worktree::mark_removed(
            &db.pool,
            crate::execution::worktree::Owner::Job(1),
        )
        .await
        .unwrap();

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM worktree_touched_paths")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        db.close().await;
    }

    fn at(path: &str) -> &std::path::Path {
        std::path::Path::new(path)
    }

    /// Two measured trees sharing one file: it collides, and it names the path.
    #[tokio::test]
    async fn two_measured_trees_on_one_file_collide() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_worktree_row(
            &db.pool,
            "run",
            2,
            "project-a",
            at("C:/y"),
            Some(&"b".repeat(40)),
        )
        .await;
        seed_measurement(
            &db.pool,
            "job",
            1,
            "project-a",
            &["core/src/runs.rs", "core/src/job.rs"],
        )
        .await;
        seed_measurement(&db.pool, "run", 2, "project-a", &["core/src/runs.rs"]).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Collide);
        assert_eq!(
            collisions.observed.overlaps[0].paths,
            vec!["core/src/runs.rs".to_string()]
        );
        db.close().await;
    }

    /// A live tree with no row: `not_measured`, and **never** `clean`. It is the outcome this
    /// module exists not to produce by accident.
    #[tokio::test]
    async fn a_live_tree_with_no_measurement_makes_the_project_not_measured() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_worktree_row(
            &db.pool,
            "run",
            2,
            "project-a",
            at("C:/y"),
            Some(&"b".repeat(40)),
        )
        .await;
        seed_measurement(&db.pool, "job", 1, "project-a", &["a.rs"]).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::NotMeasured);
        db.close().await;
    }

    /// A measurement older than the birth of the tree it claims to describe does not describe it.
    #[tokio::test]
    async fn a_measurement_older_than_the_tree_it_describes_does_not_count() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        sqlx::query("UPDATE worktrees SET created_at = '2026-06-01T00:00:00Z'")
            .execute(&db.pool)
            .await
            .unwrap();
        seed_measurement_at(
            &db.pool,
            "job",
            1,
            "project-a",
            &["a.rs"],
            "2026-05-01T00:00:00Z",
        )
        .await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::NotMeasured);
        db.close().await;
    }

    /// An old measurement still counts: age alone does not disqualify one.
    #[tokio::test]
    async fn a_measurement_taken_long_ago_still_counts() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        let long_ago = (chrono::Utc::now() - chrono::Duration::hours(6)).to_rfc3339();
        seed_measurement_at(&db.pool, "job", 1, "project-a", &["a.rs"], &long_ago).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Clean);
        db.close().await;
    }

    /// A malformed `paths` reads as ABSENT, never as an empty set. Empty would claim "I measured
    /// and it touched nothing", which is something a read error did not say.
    #[tokio::test]
    async fn a_malformed_path_list_reads_as_absent_and_not_as_empty() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        sqlx::query(
            "INSERT INTO worktree_touched_paths (owner_kind, owner_id, project_id, paths, measured_at)
             VALUES ('job', 1, 'project-a', 'not json at all', ?)",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&db.pool)
        .await
        .unwrap();

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::NotMeasured);
        db.close().await;
    }

    /// A tree with `removed_at` contributes nothing on the READ side — the twin of the test that
    /// proves the write side. Without this half, a row that survived `forget` would let
    /// a tree no longer on disk carry on colliding with one that is.
    #[tokio::test]
    async fn a_removed_worktree_contributes_nothing_even_if_its_measurement_survives() {
        let db = crate::storage::TempDb::new().await;
        let base = "a".repeat(40);
        seed_worktree_row(&db.pool, "job", 1, "project-a", at("C:/x"), Some(&base)).await;
        seed_worktree_row(&db.pool, "job", 2, "project-a", at("C:/y"), Some(&base)).await;
        seed_measurement(&db.pool, "job", 1, "project-a", &["shared.rs"]).await;
        seed_measurement(&db.pool, "job", 2, "project-a", &["shared.rs"]).await;
        // The row is left behind on purpose: `forget` is best-effort and can fail.
        sqlx::query("UPDATE worktrees SET removed_at = '2026-08-09T00:00:00Z' WHERE owner_id = 2")
            .execute(&db.pool)
            .await
            .unwrap();

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Clean);
        assert!(collisions.observed.overlaps.is_empty());
        db.close().await;
    }

    /// The two sources do NOT collapse: a project of runs alone has the declared source in
    /// `not_measured` — runs have no items — and the observed one with a real answer.
    #[tokio::test]
    async fn a_project_of_runs_has_no_declared_source_and_a_real_observed_one() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "run",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_measurement(&db.pool, "run", 1, "project-a", &["a.rs"]).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.declared.state, State::NotMeasured);
        assert_eq!(collisions.observed.state, State::Clean);
        db.close().await;
    }

    /// The declared set is the union of the items that have not yet written anything that survives:
    /// `Pending` and `Running`. `Implemented` is OUT — its writes are already on disk, so they are
    /// already the observed source's business. `Skipped` and `GateFailed` are out on their own
    /// merit: in both the tree is reverted to where the item started, so nothing they were going to
    /// write survived.
    #[tokio::test]
    async fn the_predicted_set_is_the_items_that_have_not_written_anything_that_survives() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_worktree_row(
            &db.pool,
            "job",
            2,
            "project-a",
            at("C:/y"),
            Some(&"b".repeat(40)),
        )
        .await;
        seed_job_row(&db.pool, 1, "project-a").await;
        seed_job_row(&db.pool, 2, "project-a").await;
        seed_item(&db.pool, 1, 0, "pending", Some(&["shared.rs"])).await;
        seed_item(&db.pool, 1, 1, "implemented", Some(&["already_written.rs"])).await;
        seed_item(&db.pool, 1, 2, "skipped", Some(&["never_written.rs"])).await;
        seed_item(
            &db.pool,
            2,
            0,
            "running",
            Some(&["shared.rs", "already_written.rs", "never_written.rs"]),
        )
        .await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.declared.state, State::Collide);
        assert_eq!(
            collisions.declared.overlaps[0].paths,
            vec!["shared.rs".to_string()],
            "only what neither side has already written"
        );
        db.close().await;
    }

    /// A path predicted by a `Running` item and already written yields ONE warning, marked observed.
    #[tokio::test]
    async fn a_path_predicted_and_already_written_is_one_warning_on_the_observed_source() {
        let db = crate::storage::TempDb::new().await;
        for (id, path) in [(1, "C:/x"), (2, "C:/y")] {
            seed_worktree_row(
                &db.pool,
                "job",
                id,
                "project-a",
                at(path),
                Some(&"a".repeat(40)),
            )
            .await;
            seed_job_row(&db.pool, id, "project-a").await;
            seed_item(&db.pool, id, 0, "running", Some(&["shared.rs"])).await;
            seed_measurement(&db.pool, "job", id, "project-a", &["shared.rs"]).await;
        }

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Collide);
        assert!(
            collisions.declared.overlaps.is_empty(),
            "the stronger source wins; the warning does not appear twice"
        );
        db.close().await;
    }

    /// Two items of one team's job, both about to write the same file.
    #[tokio::test]
    async fn two_items_of_one_team_declaring_one_file_collide_as_siblings() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_team(&db.pool, "crew").await;
        seed_directed_job_row(&db.pool, 1, "project-a", Some("crew")).await;
        let first = seed_item(&db.pool, 1, 0, "pending", Some(&["shared.rs", "only-a.rs"])).await;
        let second = seed_item(&db.pool, 1, 1, "pending", Some(&["shared.rs"])).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.declared.state, State::Collide);
        assert_eq!(collisions.declared.overlaps.len(), 1);
        assert_eq!(collisions.declared.overlaps[0].a, owner("item", first));
        assert_eq!(collisions.declared.overlaps[0].b, owner("item", second));
        assert_eq!(
            collisions.declared.overlaps[0].paths,
            vec!["shared.rs".to_string()],
            "the intersection, not the union of what the two declared"
        );
        db.close().await;
    }

    /// Neither item has a checkout, and that is the whole value of the declared source: a `pending`
    /// item is the one moment a warning still arrives in time to stop something.
    #[tokio::test]
    async fn siblings_declare_before_either_of_them_has_a_tree() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_team(&db.pool, "crew").await;
        seed_directed_job_row(&db.pool, 1, "project-a", Some("crew")).await;
        seed_item(&db.pool, 1, 0, "pending", Some(&["shared.rs"])).await;
        seed_item(&db.pool, 1, 1, "pending", Some(&["shared.rs"])).await;

        let item_trees: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM worktrees WHERE owner_kind = 'item'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            item_trees, 0,
            "the point of the test is that there are none"
        );
        assert_eq!(
            for_project(&db.pool, "project-a")
                .await
                .unwrap()
                .declared
                .state,
            State::Collide
        );
        db.close().await;
    }

    /// A job with no team declares as ONE owner, and this is the regression that matters most: two
    /// of its items naming the same file is a queue writing it twice in a row, in one checkout, and
    /// calling that a collision would put a permanent warning on every ordinary job.
    #[tokio::test]
    async fn two_items_of_a_job_with_no_team_do_not_collide_with_each_other() {
        let db = crate::storage::TempDb::new().await;
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            at("C:/x"),
            Some(&"a".repeat(40)),
        )
        .await;
        seed_job_row(&db.pool, 1, "project-a").await;
        seed_item(&db.pool, 1, 0, "pending", Some(&["shared.rs"])).await;
        seed_item(&db.pool, 1, 1, "pending", Some(&["shared.rs"])).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.declared.state, State::Clean);
        assert!(collisions.declared.overlaps.is_empty());
        db.close().await;
    }

    /// A path two siblings declared and both already wrote is ONE warning, on the observed source —
    /// and the one they have not written yet is still the predicted source's to say.
    #[tokio::test]
    async fn one_path_two_siblings_wrote_is_subtracted_and_the_other_is_not() {
        let db = crate::storage::TempDb::new().await;
        let base = "a".repeat(40);
        seed_worktree_row(&db.pool, "job", 1, "project-a", at("C:/x"), Some(&base)).await;
        seed_team(&db.pool, "crew").await;
        seed_directed_job_row(&db.pool, 1, "project-a", Some("crew")).await;
        let declared = Some(&["written.rs", "still_to_write.rs"][..]);
        let first = seed_item(&db.pool, 1, 0, "running", declared).await;
        let second = seed_item(&db.pool, 1, 1, "running", declared).await;
        for id in [first, second] {
            seed_worktree_row(&db.pool, "item", id, "project-a", at("C:/i"), Some(&base)).await;
            seed_measurement(&db.pool, "item", id, "project-a", &["written.rs"]).await;
        }
        // The job's own tree has had nothing merged into it yet.
        seed_measurement(&db.pool, "job", 1, "project-a", &[]).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Collide);
        assert_eq!(
            collisions.observed.overlaps[0].paths,
            vec!["written.rs".to_string()]
        );
        assert_eq!(
            collisions.declared.overlaps[0].paths,
            vec!["still_to_write.rs".to_string()],
            "the written path is the observed source's; the unwritten one is not"
        );
        db.close().await;
    }

    /// An item's tree beside its own job's tree is one piece of work at two moments, not two
    /// pieces racing.
    #[tokio::test]
    async fn an_item_beside_its_own_job_is_one_piece_of_work_and_not_a_collision() {
        let db = crate::storage::TempDb::new().await;
        let base = "a".repeat(40);
        seed_worktree_row(&db.pool, "job", 1, "project-a", at("C:/x"), Some(&base)).await;
        seed_team(&db.pool, "crew").await;
        seed_directed_job_row(&db.pool, 1, "project-a", Some("crew")).await;
        let item = seed_item(&db.pool, 1, 0, "merging", None).await;
        seed_worktree_row(&db.pool, "item", item, "project-a", at("C:/i"), Some(&base)).await;
        seed_measurement(&db.pool, "item", item, "project-a", &["merged.rs"]).await;
        seed_measurement(&db.pool, "job", 1, "project-a", &["merged.rs"]).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Clean);
        assert!(collisions.observed.overlaps.is_empty());
        db.close().await;
    }

    /// And the negation, so the rule above is about ONE job and not about the word `item`: another
    /// job's tree is concurrent work, and an item colliding with it is exactly what this reports.
    #[tokio::test]
    async fn an_item_still_collides_with_the_tree_of_a_job_it_does_not_belong_to() {
        let db = crate::storage::TempDb::new().await;
        let base = "a".repeat(40);
        seed_worktree_row(&db.pool, "job", 1, "project-a", at("C:/x"), Some(&base)).await;
        seed_worktree_row(&db.pool, "job", 2, "project-a", at("C:/y"), Some(&base)).await;
        seed_team(&db.pool, "crew").await;
        seed_directed_job_row(&db.pool, 1, "project-a", Some("crew")).await;
        seed_job_row(&db.pool, 2, "project-a").await;
        let item = seed_item(&db.pool, 1, 0, "merging", None).await;
        seed_worktree_row(&db.pool, "item", item, "project-a", at("C:/i"), Some(&base)).await;
        seed_measurement(&db.pool, "item", item, "project-a", &["shared.rs"]).await;
        seed_measurement(&db.pool, "job", 1, "project-a", &["shared.rs"]).await;
        seed_measurement(&db.pool, "job", 2, "project-a", &["shared.rs"]).await;

        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(collisions.observed.state, State::Collide);
        let pairs: Vec<(OwnerRef, OwnerRef)> = collisions
            .observed
            .overlaps
            .iter()
            .map(|overlap| (overlap.a.clone(), overlap.b.clone()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (owner("item", item), owner("job", 2)),
                (owner("job", 1), owner("job", 2)),
            ],
            "the item's own job is dropped and nothing else is"
        );
        db.close().await;
    }

    fn live_tree(project_id: &str, owner_id: i64) -> LiveTree {
        LiveTree {
            owner_kind: "run".to_string(),
            owner_id,
            project_id: project_id.to_string(),
            path: "C:/x".to_string(),
            base_sha: Some("a".repeat(40)),
            live: true,
        }
    }

    fn dealt(taken: Vec<LiveTree>) -> Vec<(String, i64)> {
        taken
            .into_iter()
            .map(|tree| (tree.project_id, tree.owner_id))
            .collect()
    }

    /// The budget is dealt one tree per project in turn, and a project is never starved by the
    /// shape of a neighbour's work, such as one job's item trees filling the pass.
    #[test]
    fn the_measuring_budget_is_dealt_one_tree_per_project_in_turn() {
        let trees = vec![
            live_tree("busy", 1),
            live_tree("busy", 2),
            live_tree("busy", 3),
            live_tree("busy", 4),
            live_tree("quiet", 9),
        ];

        assert_eq!(
            dealt(fair_share(trees, 3)),
            vec![
                ("busy".to_string(), 1),
                ("quiet".to_string(), 9),
                ("busy".to_string(), 2),
            ],
            "the quiet project must be measured before the busy one's second lap"
        );
    }

    /// A fleet smaller than the budget is measured whole — and the dealing stops rather than
    /// looping over empty queues for ever.
    #[test]
    fn a_fleet_smaller_than_the_budget_is_measured_whole() {
        let trees = vec![
            live_tree("a", 1),
            live_tree("a", 2),
            live_tree("b", 3),
            live_tree("c", 4),
        ];

        let taken = dealt(fair_share(trees, MEASURE_CAP));

        assert_eq!(taken.len(), 4);
        assert!(taken.contains(&("a".to_string(), 2)));
    }

    /// A single project with more trees than the budget still loses its tail, because there is
    /// nobody to share with. What went away is the loser being chosen by somebody else's work.
    #[test]
    fn one_project_over_the_budget_loses_its_own_tail_in_order() {
        let trees = vec![live_tree("a", 1), live_tree("a", 2), live_tree("a", 3)];

        assert_eq!(
            dealt(fair_share(trees, 2)),
            vec![("a".to_string(), 1), ("a".to_string(), 2)]
        );
    }

    /// A state an item can take that this SQL does not know is a predicted path lost in silence —
    /// and a lost path reads as `clean`. The guard walks the explicit arms of `item_state_from` and
    /// demands each be named, minus `running`, the one that stays in. It catches the asymmetric
    /// edit: a state added to `job.rs` and not here.
    #[test]
    fn the_predicted_set_names_every_state_that_has_finished_writing() {
        // The explicit arms of `item_state_from`, minus `running`, which stays in
        // the predicted set because it is still writing.
        let finished = [
            "implemented",
            "passed",
            "failed",
            crate::execution::job::STATUS_CANCELLED,
            "gate_failed",
            "gate_errored",
            crate::execution::job::STATUS_SKIPPED,
            // The four of a parallel item. Three of them own a checkout the observed source is
            // measuring, and the fourth will never write anything at all.
            "merging",
            "conflicted",
            "reverted",
            "orphaned",
            // A red gate whose branch could not be put back: terminal, it never writes again.
            "revert_failed",
            // Taken over by a later round: terminal, and it never writes again.
            crate::execution::job::STATUS_SUPERSEDED,
        ];
        for status in finished {
            assert!(
                DECLARED_SETS_SQL.contains(&format!("'{status}'")),
                "the predicted set does not exclude `{status}`"
            );
        }
        let named = DECLARED_SETS_SQL
            .split('\'')
            .skip(1)
            .step_by(2)
            .filter(|token| !token.is_empty())
            .count();
        assert_eq!(
            named,
            finished.len() + 1,
            "the SQL names something extra (the +1 is the join's 'job'), or has lost a state"
        );
    }

    /// The measurement writes down what `changed_paths` returned, and this is where the tick and
    /// the table meet.
    #[tokio::test]
    async fn a_measuring_pass_records_what_each_live_worktree_touched() {
        let db = crate::storage::TempDb::new().await;
        let (repo, base) = crate::inspect::test_support::seeded_repo();
        std::fs::write(repo.path().join("touched.rs"), "x\n").unwrap();
        seed_worktree_row(&db.pool, "job", 1, "project-a", repo.path(), Some(&base)).await;

        measure(&db.pool).await;

        let stored: String = sqlx::query_scalar(
            "SELECT paths FROM worktree_touched_paths WHERE owner_kind = 'job' AND owner_id = 1",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(stored.contains("touched.rs"), "{stored}");
        db.close().await;
    }

    /// The whole loop, on real repositories: two live trees, each genuinely edited, measured by the
    /// real pass, and read back as a collision that names the one file they share. `only-a.rs` must
    /// NOT appear, which is what makes this an intersection rather than a union.
    #[tokio::test]
    async fn two_real_trees_editing_one_file_collide_over_exactly_that_file() {
        let db = crate::storage::TempDb::new().await;
        let (tree_a, base_a) = crate::inspect::test_support::seeded_repo();
        let (tree_b, base_b) = crate::inspect::test_support::seeded_repo();
        std::fs::write(tree_a.path().join("shared.rs"), "written by a\n").unwrap();
        std::fs::write(tree_a.path().join("only-a.rs"), "a alone\n").unwrap();
        std::fs::write(tree_b.path().join("shared.rs"), "written by b\n").unwrap();
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            tree_a.path(),
            Some(&base_a),
        )
        .await;
        seed_worktree_row(
            &db.pool,
            "run",
            2,
            "project-a",
            tree_b.path(),
            Some(&base_b),
        )
        .await;

        measure(&db.pool).await;
        let collisions = for_project(&db.pool, "project-a").await.unwrap();

        assert_eq!(
            collisions.observed.state,
            State::Collide,
            "two real trees on one file did not read as a collision"
        );
        assert_eq!(
            collisions.observed.overlaps.len(),
            1,
            "one pair of trees should produce one overlap"
        );
        assert_eq!(
            collisions.observed.overlaps[0].paths,
            vec!["shared.rs".to_string()],
            "the overlap is not the intersection of what the two trees touched"
        );
        db.close().await;
    }

    /// A worktree with no base is left unmeasured, and the missing row is what the read turns into
    /// `not_measured`. Writing an empty set would say "I measured, and it touched nothing".
    #[tokio::test]
    async fn a_worktree_with_no_base_is_left_unmeasured_rather_than_measured_empty() {
        let db = crate::storage::TempDb::new().await;
        let (repo, _) = crate::inspect::test_support::seeded_repo();
        seed_worktree_row(&db.pool, "job", 1, "project-a", repo.path(), None).await;

        measure(&db.pool).await;

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM worktree_touched_paths")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        db.close().await;
    }

    /// A git that refuses erases the previous row. Keeping it would let a measurement that has
    /// stopped being taken carry on answering `clean`.
    #[tokio::test]
    async fn a_measurement_that_fails_removes_the_previous_answer() {
        let db = crate::storage::TempDb::new().await;
        let absent = std::path::Path::new("C:/nucleos-does-not-exist");
        seed_worktree_row(
            &db.pool,
            "job",
            1,
            "project-a",
            absent,
            Some(&"a".repeat(40)),
        )
        .await;
        seed_measurement(&db.pool, "job", 1, "project-a", &["stale.rs"]).await;

        measure(&db.pool).await;

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM worktree_touched_paths")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        db.close().await;
    }

    fn fingerprint_of(tag: u64) -> Fingerprint {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(tag);
        Fingerprint {
            path: "tree".to_string(),
            base_sha: "a".repeat(40),
            index: (at, 10),
            head: at,
            root: at,
        }
    }

    #[test]
    fn an_unchanged_fresh_fingerprint_does_not_need_measuring() {
        let now = Instant::now();
        let prev = (fingerprint_of(1), now);
        assert!(!needs_measure(Some(&prev), Some(&fingerprint_of(1)), now));
    }

    #[test]
    fn a_changed_fingerprint_or_none_remembered_needs_measuring() {
        let now = Instant::now();
        let prev = (fingerprint_of(1), now);
        assert!(needs_measure(Some(&prev), Some(&fingerprint_of(2)), now));
        assert!(needs_measure(None, Some(&fingerprint_of(1)), now));
    }

    #[test]
    fn a_fingerprint_that_could_not_be_taken_always_needs_measuring() {
        let now = Instant::now();
        let prev = (fingerprint_of(1), now);
        assert!(needs_measure(Some(&prev), None, now));
    }

    #[test]
    fn an_unchanged_fingerprint_older_than_the_ceiling_needs_measuring() {
        let then = Instant::now();
        let prev = (fingerprint_of(1), then);
        let later = then + REMEASURE_AFTER;
        assert!(needs_measure(Some(&prev), Some(&fingerprint_of(1)), later));
        let sooner = then + REMEASURE_AFTER - std::time::Duration::from_secs(1);
        assert!(!needs_measure(
            Some(&prev),
            Some(&fingerprint_of(1)),
            sooner
        ));
    }

    #[test]
    fn a_real_checkout_has_a_fingerprint_and_a_missing_one_has_none() {
        let (repo, base) = crate::inspect::test_support::seeded_repo();
        assert!(fingerprint(repo.path(), &base).is_some());
        assert!(fingerprint(std::path::Path::new("C:/nucleos-does-not-exist"), &base).is_none());
    }

    /// The ordinary case: two trees in one file.
    #[test]
    fn two_trees_touching_one_file_are_one_overlap_naming_both() {
        let sets = vec![
            (
                owner("job", 1),
                set(&["core/src/runs.rs", "core/src/job.rs"]),
            ),
            (
                owner("run", 7),
                set(&["core/src/runs.rs", "shell/src/App.tsx"]),
            ),
        ];

        let found = overlaps(&sets);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].a, owner("job", 1));
        assert_eq!(found[0].b, owner("run", 7));
        assert_eq!(found[0].paths, vec!["core/src/runs.rs".to_string()]);
    }

    /// A lone tree collides with nobody, and two disjoint trees do not either.
    #[test]
    fn disjoint_sets_and_a_lone_set_produce_nothing() {
        assert!(overlaps(&[(owner("job", 1), set(&["a.rs"]))]).is_empty());
        assert!(
            overlaps(&[
                (owner("job", 1), set(&["a.rs"])),
                (owner("job", 2), set(&["b.rs"])),
            ])
            .is_empty()
        );
    }

    /// Three trees give three pairs, and each pair is named exactly once.
    #[test]
    fn three_trees_on_one_file_give_three_pairs_each_named_once() {
        let sets = vec![
            (owner("job", 1), set(&["a.rs"])),
            (owner("job", 2), set(&["a.rs"])),
            (owner("run", 3), set(&["a.rs"])),
        ];

        let found = overlaps(&sets);

        assert_eq!(found.len(), 3);
        let pairs: Vec<(i64, i64)> = found
            .iter()
            .map(|overlap| (overlap.a.id, overlap.b.id))
            .collect();
        assert_eq!(pairs, vec![(1, 2), (1, 3), (2, 3)]);
    }

    /// When both sources name the same path it is one event, not two: the stronger one wins. What
    /// is left to the predicted source is what has not been touched yet, which is the only thing it
    /// knows how to say better.
    #[test]
    fn a_path_both_sources_name_is_left_to_the_observed_one() {
        let declared = vec![Overlap {
            a: owner("job", 1),
            b: owner("job", 2),
            paths: vec!["written.rs".into(), "still_to_write.rs".into()],
        }];
        let observed = vec![Overlap {
            a: owner("job", 1),
            b: owner("job", 2),
            paths: vec!["written.rs".into()],
        }];

        let predicted = only_predicted(declared, &observed);

        assert_eq!(predicted.len(), 1);
        assert_eq!(predicted[0].paths, vec!["still_to_write.rs".to_string()]);
    }

    /// A pair whose prediction was entirely confirmed leaves the predicted source — otherwise the
    /// card would show two warnings for a single event.
    #[test]
    fn a_pair_the_observed_source_fully_covers_leaves_the_predicted_one() {
        let declared = vec![Overlap {
            a: owner("job", 1),
            b: owner("job", 2),
            paths: vec!["written.rs".into()],
        }];
        let observed = declared.clone();

        assert!(only_predicted(declared, &observed).is_empty());
    }

    /// Different pairs do not subtract from each other. A path shared between 1 and 2 says nothing
    /// about what 1 and 3 are going to do.
    #[test]
    fn the_subtraction_is_per_pair_and_not_per_path() {
        let declared = vec![Overlap {
            a: owner("job", 1),
            b: owner("job", 3),
            paths: vec!["shared.rs".into()],
        }];
        let observed = vec![Overlap {
            a: owner("job", 1),
            b: owner("job", 2),
            paths: vec!["shared.rs".into()],
        }];

        assert_eq!(only_predicted(declared.clone(), &observed), declared);
    }
}
