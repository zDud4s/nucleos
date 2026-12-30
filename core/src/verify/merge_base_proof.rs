//! The merge-base proof of a tree gate's own reds: the ids the master comparison left to the branch
//! are run at its merge-base, and one that is red there with the same evidence is the base's.
//!
//! The evidence is the failed `verify_runs` rows of the daemon's probe at that sha (its trees are
//! clean checkouts), so a sha already proven is not run again. Whatever cannot be measured stays the
//! branch's: a proof in flight keeps the ticket pending, and one that ended without a matching row
//! leaves the id red. A test, or a test file, that the branch's diff touches is never run or excused.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::inherit::{Classification, is_capped};
use super::{Caller, GateTerms, Kind, ScopeArg, VerifyArgs, exec::Executor, probe};
use super::{runs as verify_runs, store as verify_store};
use crate::execution::git_exec;

const GIT_BUDGET: Duration = Duration::from_secs(20);

/// What the proof of one ticket concluded, stored in `verify_requests.classification`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseProof {
    /// The merge-base the ids were measured at.
    pub sha: String,
    /// `false` while the proof is in flight.
    pub finished: bool,
    /// At least one id is red at `sha` too.
    pub proved: bool,
    /// Every red id of the ticket is red at `sha` with the same evidence.
    pub all_proven: bool,
    /// Every red id is excused, by this proof or by the master comparison, and at least one by this
    /// proof.
    pub excused: bool,
}

/// Whether ticket `ticket_id` has reds and every one of them is inherited and proven by the
/// merge-base proof, none in a file the branch changed. A red only the master incident holds, one
/// still pending, unproven or unknown, all read `false`.
pub async fn all_red_proven_inherited(
    pool: &SqlitePool,
    ticket_id: i64,
) -> Result<bool, sqlx::Error> {
    Ok(stored_proof(pool, ticket_id)
        .await?
        .is_some_and(|proof| proof.finished && proof.all_proven))
}

const LANDING_POLL: Duration = Duration::from_millis(500);

/// The land rule of a merge into the integration branch: whether every red of the finished gate
/// ticket `ticket_id` is red at `base` (the branch being landed on, not yet moved) with the same
/// evidence, none in a file the merge changes. Starts the proof and waits up to `wait` for it.
///
/// A unit that was not measured, a red with no test ids, and a proof that did not end all read
/// `false`. An `already_failing` annotation alone proves nothing. A `true` does not make the merge
/// green: the caller must not mark it as covered.
pub(crate) async fn prove_landing(
    executor: &Arc<Executor>,
    ticket_id: i64,
    project_root: &Path,
    worktree: &Path,
    base: &str,
    wait: Duration,
) -> bool {
    let pool = &executor.pool;
    let Ok(Some((ticket, _))) = super::read_ticket_with(pool, None, ticket_id, false).await else {
        return false;
    };
    let measured = ticket.units.iter().all(|unit| {
        matches!(unit.status.as_str(), "failed" | "passed") || unit.status.starts_with("skipped")
    });
    if !ticket.done || ticket.verdict.as_deref() != Some("failed") || !measured {
        return false;
    }
    let mut failed: Vec<OwnReds> = Vec::new();
    for (index, unit) in ticket.units.iter().enumerate() {
        if unit.status != "failed" {
            continue;
        }
        let ids: BTreeSet<String> = unit.failed_tests.iter().flatten().cloned().collect();
        let Some(group) = unit.group.clone().filter(|_| !ids.is_empty()) else {
            return false;
        };
        failed.push(OwnReds {
            index,
            group,
            ids,
            output_tail: unit.output_tail.clone().unwrap_or_default(),
            failed_files: unit.failed_files.clone(),
        });
    }
    let target = Target {
        ticket: ticket_id,
        project_id: &ticket.project_id,
        project_root,
        worktree,
        base,
    };
    let deadline = Instant::now() + wait;
    let mut state: Option<BaseProof> = None;
    loop {
        let units = failed.clone();
        match step(pool, Some(executor), &target, units, state.as_ref()).await {
            Step::Idle => return false,
            Step::Launch(launch) => {
                let pending = BaseProof {
                    sha: launch.sha.clone(),
                    ..BaseProof::default()
                };
                store_proof(pool, ticket_id, &pending).await;
                state = Some(pending);
                launch.spawn();
            }
            Step::Pending => {}
            Step::Done { sha, proven } => {
                let all_proven = !failed.is_empty()
                    && failed.iter().all(|unit| {
                        proven
                            .get(&unit.index)
                            .is_some_and(|got| unit.ids.is_subset(got))
                    });
                let proof = BaseProof {
                    sha,
                    finished: true,
                    proved: !proven.is_empty(),
                    all_proven,
                    excused: all_proven,
                };
                store_proof(pool, ticket_id, &proof).await;
                return all_proven;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(LANDING_POLL).await;
    }
}

/// A merge ticket is never classified, so its column holds the proof alone.
async fn store_proof(pool: &SqlitePool, ticket_id: i64, proof: &BaseProof) {
    let stored = Classification {
        base_proof: Some(proof.clone()),
        ..Classification::default()
    };
    let Ok(json) = serde_json::to_string(&stored) else {
        return;
    };
    if let Err(error) = verify_store::set_classification_draft(pool, ticket_id, &json).await {
        tracing::warn!(%error, ticket = ticket_id, "verify: cannot store the merge-base proof");
    }
}

/// The merge-base sha of a ticket whose every red is excused, with the proof's help.
pub(super) async fn excused_at(pool: &SqlitePool, ticket_id: i64) -> Option<String> {
    stored_proof(pool, ticket_id)
        .await
        .inspect_err(|error| tracing::warn!(%error, "verify: cannot read the merge-base proof"))
        .ok()?
        .filter(|proof| proof.finished && proof.excused)
        .map(|proof| proof.sha)
}

async fn stored_proof(pool: &SqlitePool, ticket_id: i64) -> Result<Option<BaseProof>, sqlx::Error> {
    Ok(verify_store::get_request(pool, ticket_id)
        .await?
        .and_then(|request| request.classification)
        .and_then(|raw| serde_json::from_str::<Classification>(&raw).ok())
        .and_then(|stored| stored.base_proof))
}

/// One failed unit's ids the master comparison left to the branch.
#[derive(Clone)]
pub(super) struct OwnReds {
    pub index: usize,
    pub group: String,
    pub ids: BTreeSet<String>,
    pub output_tail: String,
    pub failed_files: Vec<String>,
}

pub(super) struct Target<'a> {
    pub ticket: i64,
    pub project_id: &'a str,
    pub project_root: &'a Path,
    pub worktree: &'a Path,
    pub base: &'a str,
}

pub(super) enum Step {
    /// Nothing to prove, or nobody able to run the proof: the ids stay as they are.
    Idle,
    /// Record the proof as pending, then start it.
    Launch(Launch),
    Pending,
    /// The proof is over: unit index -> the ids red at `sha` too.
    Done {
        sha: String,
        proven: BTreeMap<usize, BTreeSet<String>>,
    },
}

/// Where `ticket`'s proof stands. `state` is what was stored; a finished one is never asked again.
pub(super) async fn step(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    target: &Target<'_>,
    units: Vec<OwnReds>,
    state: Option<&BaseProof>,
) -> Step {
    if state.is_some_and(|proof| proof.finished) {
        return Step::Idle;
    }
    let deadline = Instant::now() + GIT_BUDGET;
    // Without the diff, or the sha, nothing can be vouched for.
    let Ok(diff) = super::changed_paths(target.worktree, target.base, deadline).await else {
        return Step::Idle;
    };
    let diff: BTreeSet<String> = diff.into_iter().collect();
    let units: Vec<OwnReds> = units
        .into_iter()
        .filter_map(|unit| untouched(unit, &diff))
        .collect();
    if units.is_empty() {
        return Step::Idle;
    }
    let sha = match state {
        Some(proof) => proof.sha.clone(),
        None => match commit_of(target.worktree, target.base).await {
            Some(sha) => sha,
            None => return Step::Idle,
        },
    };
    let rows = match red_rows(pool, target.project_id, &sha).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "verify: cannot read the runs of the merge-base");
            return Step::Idle;
        }
    };
    let proven = proven_ids(&units, &rows);
    let missing = missing_ids(&units, &proven);
    let key = (
        target.worktree.to_string_lossy().into_owned(),
        target.ticket,
    );
    if missing.is_empty() {
        return Step::Done { sha, proven };
    }
    if state.is_some() {
        // In flight, or over (a restart included) with nothing more to say.
        return if in_flight().contains(&key) {
            Step::Pending
        } else {
            Step::Done { sha, proven }
        };
    }
    let Some(executor) = executor else {
        return Step::Idle;
    };
    if !in_flight().insert(key.clone()) {
        return Step::Pending;
    }
    Step::Launch(Launch {
        flight: Flight(key),
        executor: executor.clone(),
        project_id: target.project_id.to_owned(),
        project_root: target.project_root.to_path_buf(),
        sha,
        recheck: missing,
    })
}

static IN_FLIGHT: Mutex<BTreeSet<(String, i64)>> = Mutex::new(BTreeSet::new());

fn in_flight() -> std::sync::MutexGuard<'static, BTreeSet<(String, i64)>> {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Held by the proof's task from before it is spawned; dropping it, however the task ends, frees it.
struct Flight((String, i64));

impl Drop for Flight {
    fn drop(&mut self) {
        in_flight().remove(&self.0);
    }
}

pub(super) struct Launch {
    flight: Flight,
    executor: Arc<Executor>,
    project_id: String,
    project_root: PathBuf,
    pub sha: String,
    recheck: Vec<(String, Vec<String>)>,
}

impl Launch {
    pub(super) fn spawn(self) {
        tokio::spawn(async move {
            let _flight = self.flight;
            let ran = run(
                &self.executor,
                &self.project_id,
                &self.project_root,
                &self.sha,
                self.recheck,
            )
            .await;
            if let Err(error) = ran {
                tracing::warn!(%error, sha = %self.sha, "verify: the merge-base proof did not run");
            }
        });
    }
}

/// Runs exactly `recheck` at `sha`, in the probe's tree and under its lock. The answer is read back
/// from the rows the units leave.
async fn run(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    sha: &str,
    recheck: Vec<(String, Vec<String>)>,
) -> Result<(), String> {
    let _tree = probe::tree_lock(project_id).lock_owned().await;
    let deadline = Instant::now() + GIT_BUDGET;
    let tree = git_exec::prepare_probe_worktree(project_root, sha, deadline).await?;
    let args = VerifyArgs {
        kind: Kind::Test,
        scope: ScopeArg::Scope,
        worktree: Some(tree.to_string_lossy().into_owned()),
        files: None,
        base: None,
        wait: false,
        cover: false,
        task_id: None,
        groups: None,
        force: false,
    };
    let terms = GateTerms {
        recheck: Some(recheck),
        ..GateTerms::default()
    };
    let (id, _) = super::submit_with(executor, Caller::Probe, &args, true, terms)
        .await
        .map_err(|error| error.message().to_owned())?;
    // `red_rows` looks the units up by `sha`, which a queued row does not carry.
    verify_runs::stamp_sha(&executor.pool, id, sha)
        .await
        .map_err(|error| error.to_string())?;
    probe::settle_units(executor, &[id]).await?;
    Ok(())
}

async fn commit_of(worktree: &Path, rev: &str) -> Option<String> {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{rev}^{{commit}}"));
    let output = tokio::time::timeout(GIT_BUDGET, command.output())
        .await
        .ok()?
        .ok()?;
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !sha.is_empty()).then_some(sha)
}

/// One red probe run at the merge-base.
struct RedRow {
    group: String,
    tests: BTreeSet<String>,
    errors: BTreeSet<String>,
}

async fn red_rows(pool: &SqlitePool, project_id: &str, sha: &str) -> sqlx::Result<Vec<RedRow>> {
    let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT group_name, output_tail FROM verify_runs \
         WHERE project_id = ? AND sha = ? AND requested_by = ? AND status = ?",
    )
    .bind(project_id)
    .bind(sha)
    .bind(verify_runs::REQUESTED_BY_PROBE)
    .bind(verify_runs::STATUS_FAILED)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(group, tail)| {
            let tail = tail?;
            // An incomplete or unnamed red set matches nothing.
            let tests = super::failures::extract(&tail)?.tests;
            Some(RedRow {
                group: group?,
                tests: tests.into_iter().collect(),
                errors: error_locations(&tail),
            })
        })
        .collect())
}

/// `error[E…] file:line` of every compile error in `output`.
fn error_locations(output: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut code: Option<String> = None;
    for line in crate::knowledge::strip_ansi(output).lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("error[") {
            code = rest.split_once(']').map(|(code, _)| code.to_owned());
        } else if let Some(location) = line.strip_prefix("--> ")
            && let Some(code) = code.take()
        {
            let mut parts = location.replace('\\', "/");
            // `file:line:col`: the column is not evidence.
            if let Some((head, _)) = parts.rsplit_once(':') {
                parts = head.to_owned();
            }
            found.insert(format!("{code} {parts}"));
        }
    }
    found
}

fn proven_ids(units: &[OwnReds], rows: &[RedRow]) -> BTreeMap<usize, BTreeSet<String>> {
    let mut proven = BTreeMap::new();
    for unit in units {
        let errors = error_locations(&unit.output_tail);
        let ids: BTreeSet<String> = unit
            .ids
            .iter()
            .filter(|id| {
                rows.iter().any(|row| {
                    row.group == unit.group
                        && row.tests.contains(*id)
                        && errors.is_subset(&row.errors)
                })
            })
            .cloned()
            .collect();
        if !ids.is_empty() {
            proven.insert(unit.index, ids);
        }
    }
    proven
}

/// The `(group, ids)` still without evidence.
fn missing_ids(
    units: &[OwnReds],
    proven: &BTreeMap<usize, BTreeSet<String>>,
) -> Vec<(String, Vec<String>)> {
    let mut missing: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for unit in units {
        for id in &unit.ids {
            if !proven.get(&unit.index).is_some_and(|ids| ids.contains(id)) {
                missing
                    .entry(unit.group.clone())
                    .or_default()
                    .insert(id.clone());
            }
        }
    }
    missing
        .into_iter()
        .map(|(group, ids)| (group, ids.into_iter().collect()))
        .collect()
}

/// `unit` without the ids the branch's diff touches, or `None` when nothing of it may be excused: a
/// red set that is empty or capped, or a unit naming a changed file.
fn untouched(mut unit: OwnReds, diff: &BTreeSet<String>) -> Option<OwnReds> {
    if unit.ids.iter().any(|id| is_capped(id)) {
        return None;
    }
    let names_changed = unit
        .failed_files
        .iter()
        .map(|file| file.replace('\\', "/"))
        .chain(path_tokens(&unit.output_tail))
        .any(|path| diff.iter().any(|changed| same_file(changed, &path)));
    if names_changed {
        return None;
    }
    unit.ids
        .retain(|id| !diff.iter().any(|changed| test_in_file(id, changed)));
    (!unit.ids.is_empty()).then_some(unit)
}

// The three below mirror `tree_job::inherited_wait::own_red`'s matching, which is private to it.

fn path_tokens(text: &str) -> Vec<String> {
    text.replace('\\', "/")
        .split(|c: char| c.is_whitespace() || "\"'`()[]<>,;|=".contains(c))
        .filter_map(|word| {
            let word = word.split(':').next()?.trim_end_matches('.');
            let (_, name) = word.rsplit_once('/')?;
            let (stem, ext) = name.rsplit_once('.')?;
            let ext_like =
                (1..=6).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric());
            (!stem.is_empty() && ext_like).then(|| word.trim_start_matches("./").to_owned())
        })
        .collect()
}

fn same_file(changed: &str, path: &str) -> bool {
    changed == path
        || changed.ends_with(&format!("/{path}"))
        || path.ends_with(&format!("/{changed}"))
}

fn test_in_file(id: &str, changed: &str) -> bool {
    if id.replace('\\', "/").contains(changed) {
        return true;
    }
    let mut segments: Vec<&str> = id.split("::").collect();
    segments.pop();
    let shortest = segments.len().saturating_sub(1).max(1);
    (shortest..=segments.len())
        .filter(|&length| length > 0)
        .any(|length| {
            let module = segments[..length].join("/");
            same_file(changed, &format!("{module}.rs"))
                || same_file(changed, &format!("{module}/mod.rs"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) {
        let done = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    }

    /// A repo whose branch changed `src/mine.rs` since `HEAD~1`.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "master"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        for text in ["one", "two"] {
            std::fs::write(root.join("src/mine.rs"), text).unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-q", "-m", text]);
        }
        dir
    }

    fn red_output(id: &str, line: u32) -> String {
        format!(
            "error[E0425]: gone\n  --> src/other.rs:{line}:5\nrunning 1 tests\n\
             test {id} ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n"
        )
    }

    fn own(id: &str, tail: String) -> Vec<OwnReds> {
        vec![OwnReds {
            index: 0,
            group: "core".to_owned(),
            ids: BTreeSet::from([id.to_owned()]),
            output_tail: tail,
            failed_files: Vec::new(),
        }]
    }

    async fn pool_with_base_red(repo: &Path, id: &str) -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        let sha = commit_of(repo, "HEAD~1").await.unwrap();
        verify_runs::record(
            &pool,
            &verify_runs::Row {
                project_id: Some("p"),
                worktree: "w",
                sha: Some(&sha),
                scope: verify_runs::SCOPE_FULL,
                origin: "verify",
                origin_id: None,
                ordinal: None,
                requested_by: verify_runs::REQUESTED_BY_PROBE,
                group_name: Some("core"),
                kind: Some("test"),
                argv: "[]",
                fingerprint: None,
                status: verify_runs::STATUS_FAILED,
                exit_code: Some(1),
                duration_ms: 1,
                started_at: "2026-12-26T00:00:00Z",
                finished_at: "2026-12-26T00:00:01Z",
                output_tail: Some(&red_output(id, 3)),
            },
        )
        .await
        .unwrap();
        pool
    }

    async fn ask(
        pool: &SqlitePool,
        repo: &Path,
        units: Vec<OwnReds>,
        state: Option<&BaseProof>,
    ) -> Step {
        let target = Target {
            ticket: 7,
            project_id: "p",
            project_root: repo,
            worktree: repo,
            base: "HEAD~1",
        };
        step(pool, None, &target, units, state).await
    }

    fn proven(step: Step) -> Option<BTreeMap<usize, BTreeSet<String>>> {
        match step {
            Step::Done { proven, .. } => Some(proven),
            _ => None,
        }
    }

    #[tokio::test]
    async fn the_same_red_at_the_merge_base_is_inherited() {
        let repo = repo();
        let pool = pool_with_base_red(repo.path(), "other::boom").await;
        let units = own("other::boom", red_output("other::boom", 3));
        let got =
            proven(ask(&pool, repo.path(), units, None).await).expect("proven from the cache");
        assert!(got[&0].contains("other::boom"));
    }

    #[tokio::test]
    async fn different_evidence_at_the_merge_base_is_not_inherited() {
        let repo = repo();
        let pool = pool_with_base_red(repo.path(), "other::boom").await;
        for units in [
            own("other::boom", red_output("other::boom", 9)),
            own("other::else", red_output("other::else", 3)),
        ] {
            // Nothing cached matches and nobody can run it: the red stays.
            assert!(matches!(
                ask(&pool, repo.path(), units, None).await,
                Step::Idle
            ));
        }
    }

    #[tokio::test]
    async fn a_test_or_file_the_diff_touches_is_never_excused() {
        let repo = repo();
        for id in ["mine::boom", "mine::tests::boom"] {
            let pool = pool_with_base_red(repo.path(), id).await;
            let units = own(id, red_output(id, 3));
            assert!(matches!(
                ask(&pool, repo.path(), units, None).await,
                Step::Idle
            ));
        }
        let pool = pool_with_base_red(repo.path(), "other::boom").await;
        let tail = format!(
            "{}panicked at src/mine.rs:1:1\n",
            red_output("other::boom", 3)
        );
        let units = own("other::boom", tail);
        assert!(matches!(
            ask(&pool, repo.path(), units, None).await,
            Step::Idle
        ));
    }

    #[tokio::test]
    async fn a_capped_red_set_is_never_a_match() {
        let repo = repo();
        let pool = pool_with_base_red(repo.path(), "other::boom").await;
        let mut units = own("other::boom", red_output("other::boom", 3));
        units[0].ids.insert("... and 3 more".to_owned());
        assert!(matches!(
            ask(&pool, repo.path(), units, None).await,
            Step::Idle
        ));
    }

    #[tokio::test]
    async fn a_proof_in_flight_stays_pending_and_one_that_ran_nothing_proves_nothing() {
        let repo = repo();
        let pool = crate::testdb::fresh_pool().await;
        let state = BaseProof {
            sha: commit_of(repo.path(), "HEAD~1").await.unwrap(),
            ..BaseProof::default()
        };
        let units = || own("other::boom", red_output("other::boom", 3));
        let key = (repo.path().to_string_lossy().into_owned(), 7);
        in_flight().insert(key.clone());
        let flight = Flight(key);
        assert!(matches!(
            ask(&pool, repo.path(), units(), Some(&state)).await,
            Step::Pending
        ));
        drop(flight);
        let got = proven(ask(&pool, repo.path(), units(), Some(&state)).await);
        assert_eq!(got, Some(BTreeMap::new()));
    }

    #[tokio::test]
    async fn only_a_finished_proof_of_every_red_answers_the_query() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(!all_red_proven_inherited(&pool, 99).await.unwrap());
        let id = verify_store::insert_request(
            &pool,
            &verify_store::NewRequest {
                project_id: "p",
                worktree: "w",
                kind: "test",
                scope: "scope",
                base: Some("master"),
                priority: 0,
                caller: "job:1",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        let proof = BaseProof {
            sha: "abc".to_owned(),
            finished: true,
            proved: true,
            all_proven: true,
            excused: true,
        };
        for (stored, expected) in [
            // A split against the master incident alone holds no proof.
            (None, false),
            (
                Some(BaseProof {
                    finished: false,
                    ..proof.clone()
                }),
                false,
            ),
            (
                Some(BaseProof {
                    all_proven: false,
                    ..proof.clone()
                }),
                false,
            ),
            (Some(proof), true),
        ] {
            let classification = Classification {
                base_proof: stored,
                ..Classification::default()
            };
            let json = serde_json::to_string(&classification).unwrap();
            verify_store::set_classification_draft(&pool, id, &json)
                .await
                .unwrap();
            assert_eq!(all_red_proven_inherited(&pool, id).await.unwrap(), expected);
        }
    }
}
