//! Standing answers for the questions whose right answer is always the same, so they never reach
//! the owner's inbox.
//!
//! [`sweep`] (called from `auto_default::sweep`) answers, with the origin `auto_default` and the
//! reason in the answer text:
//!
//! - a path-fence refusal: widen the branch's paths to the files it touched, unless a sibling
//!   branch that is still working declares one of them (then the owner keeps the question);
//! - "produced no change": drop the branch, unless another branch of the tree waits on it as its
//!   base (the drop would cascade; the owner keeps the question);
//! - "ticket launched twice": keep the most recent launch, when no older launch of the ticket is
//!   still unfinished (otherwise the owner keeps the question).
//!
//! Blocked and gate-failed questions are never answered here. The kill switch is
//! `autonomy.auto_default: false`, as for the other defaults.

use sqlx::SqlitePool;

use super::auto_default::Config;
use super::decision_kind::is_governance_path;
use super::decisions::{self, STATUS_OPEN};
use super::docs_paths::owns;
use super::fence_scope::AUTO_WIDEN_MAX;
use super::model::{Branch, Manifest};
use super::path_fence::files_named_in;
use super::retry::FROM_BASE_MARK;
use super::store;
use crate::state::AppState;

/// The `origin` of every answer given here.
const ORIGIN: &str = "auto_default";

/// What a question asks, as far as a standing answer cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    FenceOutOfPaths,
    NoChange,
    TicketLaunchedTwice,
}

/// The kind of a question, read from its wording; `None` when no standing answer applies.
pub(super) fn classify(question: &str) -> Option<Standing> {
    if question.contains("cannot merge into")
        && question.contains("outside its declared paths")
        && !question.contains(FROM_BASE_MARK)
        && !question.contains("migration whose number")
    {
        return Some(Standing::FenceOutOfPaths);
    }
    if question.starts_with("Branch ") && question.contains(" produced no change") {
        return Some(Standing::NoChange);
    }
    if question.starts_with("Ticket #") && question.contains("was launched twice") {
        return Some(Standing::TicketLaunchedTwice);
    }
    None
}

/// The files of `files` that a sibling of the branch on `node_id`, still working, declares.
pub(super) fn owned_by_working_sibling<'a>(
    branches: impl Iterator<Item = &'a Branch>,
    node_id: &str,
    files: &[String],
) -> Vec<String> {
    let siblings: Vec<&Branch> = branches
        .filter(|branch| {
            branch.node_id.as_deref() != Some(node_id)
                && !matches!(branch.state.as_str(), "merged" | "dropped" | "done")
        })
        .collect();
    files
        .iter()
        .filter(|file| {
            siblings
                .iter()
                .any(|branch| branch.paths.iter().any(|glob| owns(glob, file)))
        })
        .cloned()
        .collect()
}

/// Whether a branch of the tree that is not yet merged or dropped has `name` as its base, or a
/// queued start waits for `name` to merge. Dropping `name` would drop all of them in cascade.
fn has_waiting_dependents(manifest: &Manifest, name: &str) -> bool {
    let in_manifest = manifest.branches.values().any(|branch| {
        branch.name != name
            && branch.base.as_deref() == Some(name)
            && !matches!(branch.state.as_str(), "merged" | "dropped")
    });
    in_manifest
        || manifest
            .extra
            .get("pending_starts")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|pending| {
                pending
                    .values()
                    .any(|record| record["waits_for_base"].as_str() == Some(name))
            })
}

/// An open decision as the sweep reads it: id, tree id, node id, question.
type OpenRow = (String, Option<String>, Option<String>, String);

/// One pass over the open decisions. A failure on one is logged and stops no other.
pub(super) async fn sweep(state: &AppState) {
    let rows: Result<Vec<OpenRow>, _> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question FROM decisions WHERE status = ? ORDER BY at, id",
    )
    .bind(STATUS_OPEN)
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not list the open decisions for standing answers");
            return;
        }
    };
    for (id, tree_id, node_id, question) in rows {
        let Some(kind) = classify(&question) else {
            continue;
        };
        if let Err(error) = settle(state, kind, &id, tree_id, node_id, &question).await {
            tracing::warn!(decision = %id, ?kind, %error, "standing answer failed");
        }
    }
}

async fn settle(
    state: &AppState,
    kind: Standing,
    id: &str,
    tree_id: Option<String>,
    node_id: Option<String>,
    question: &str,
) -> Result<(), String> {
    let pool = &state.pool;
    match kind {
        Standing::TicketLaunchedTwice => {
            if tree_id.is_some() || !ticket_launches_settled(pool, id).await? {
                return Ok(());
            }
            let text = "Keep the most recent launch: no older launch of this ticket is still \
                        running (standing answer, auto_default).";
            answer(decisions::answer(pool, id, text, ORIGIN).await)
        }
        Standing::FenceOutOfPaths | Standing::NoChange => {
            let (Some(tree_id), Some(node_id)) = (tree_id, node_id) else {
                return Ok(());
            };
            let Some(job) = store::load(pool, &tree_id)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(());
            };
            if !Config::load(&job.manifest.project_root).enabled {
                return Ok(());
            }
            if kind == Standing::NoChange {
                let name = job
                    .manifest
                    .branches
                    .values()
                    .find(|branch| branch.node_id.as_deref() == Some(node_id.as_str()))
                    .map(|branch| branch.name.as_str());
                if name.is_some_and(|name| has_waiting_dependents(&job.manifest, name)) {
                    tracing::info!(
                        decision = id,
                        "no-change drop left to the owner: other branches wait on this one"
                    );
                    return Ok(());
                }
                let text =
                    "Drop the branch: it produced no change (standing answer, auto_default).";
                return answer(decisions::answer_dropping(pool, id, text, ORIGIN).await);
            }
            let files = files_named_in(question);
            if files.is_empty() {
                return Ok(());
            }
            let taken = owned_by_working_sibling(job.manifest.branches.values(), &node_id, &files);
            let Some(text) = fence_answer(&files, &taken) else {
                tracing::info!(
                    decision = id,
                    ?taken,
                    count = files.len(),
                    "fence left to the decision run: a sibling owns files or too many are outside"
                );
                return Ok(());
            };
            answer(
                super::relaunch::answer_and_relaunch(state, id, &text, ORIGIN)
                    .await
                    .map(|_| ()),
            )
        }
    }
}

/// The standing widen answer for a fence refusal, or `None` when the question must go on to the
/// normal decision run: a working sibling owns some of the files, or more than
/// `AUTO_WIDEN_MAX` files are outside (a stale base or master merge, not a real widening).
fn fence_answer(files: &[String], taken: &[String]) -> Option<String> {
    if !taken.is_empty()
        || files.len() > AUTO_WIDEN_MAX
        || files.iter().any(|file| is_governance_path(file))
    {
        return None;
    }
    Some(format!(
        "Widen this branch's paths to include the {} files it touched (standing answer, \
         auto_default: no working sibling owns them).",
        files.len()
    ))
}

/// An answer that lost a race or found nothing to act on is not a failure.
fn answer<T>(result: Result<T, decisions::DecisionError>) -> Result<(), String> {
    match result {
        Ok(_)
        | Err(decisions::DecisionError::AlreadyDecided(_) | decisions::DecisionError::Invalid(_)) => {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Whether at most one launch tree of the ticket named by the decision id `ticket-<n>` is still
/// unfinished (the most recent one, which is kept).
async fn ticket_launches_settled(pool: &SqlitePool, decision_id: &str) -> Result<bool, String> {
    let Some(number) = decision_id.strip_prefix("ticket-") else {
        return Ok(false);
    };
    if number.parse::<i64>().is_err() {
        return Ok(false);
    }
    let unfinished: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_jobs WHERE id LIKE ? AND state != 'finished'",
    )
    .bind(format!("ticket-{number}-%"))
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(unfinished <= 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch(name: &str, node: &str, state: &str, paths: &[&str]) -> Branch {
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let mut branch = Branch::new(name, &paths, "leaf", None);
        branch.node_id = Some(node.to_owned());
        branch.state = state.to_owned();
        branch
    }

    fn manifest_of(branches: Vec<Branch>) -> Manifest {
        let mut manifest = Manifest::new("t", "feat/t", "goal", "C:/p", &[]);
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        manifest
    }

    #[test]
    fn a_no_change_branch_with_a_waiting_dependent_is_not_auto_dropped() {
        let mut child = branch("child", "nc", "pending", &["c/**"]);
        child.base = Some("empty".to_owned());
        let manifest = manifest_of(vec![branch("empty", "ne", "parked", &["e/**"]), child]);
        assert!(has_waiting_dependents(&manifest, "empty"));

        let mut queued = manifest_of(vec![branch("empty", "ne", "parked", &["e/**"])]);
        queued.extra.insert(
            "pending_starts".to_owned(),
            serde_json::json!({"later": {"waits_for_base": "empty"}}),
        );
        assert!(has_waiting_dependents(&queued, "empty"));
    }

    #[test]
    fn a_no_change_branch_without_waiting_dependents_is_still_auto_dropped() {
        let mut done = branch("done", "nd", "merged", &["d/**"]);
        done.base = Some("empty".to_owned());
        let mut gone = branch("gone", "ng", "dropped", &["g/**"]);
        gone.base = Some("empty".to_owned());
        let manifest = manifest_of(vec![branch("empty", "ne", "parked", &["e/**"]), done, gone]);
        assert!(!has_waiting_dependents(&manifest, "empty"));
    }

    #[test]
    fn the_three_standing_questions_are_recognised_and_the_rest_are_not() {
        let fence = "Branch api cannot merge into feat/tree: it changed files outside its declared paths [a/**]: b/x.rs. Move that change to the branch that owns those paths";
        let from_base = format!("{fence} {FROM_BASE_MARK}");
        let migration = "Branch api cannot merge into t: it changed files outside its declared paths [a]: b. Move that; and it adds a migration whose number the parent already has";
        assert_eq!(classify(fence), Some(Standing::FenceOutOfPaths));
        assert_eq!(classify(&from_base), None);
        assert_eq!(classify(migration), None);
        assert_eq!(
            classify("Branch x produced no change (empty), so nothing was merged."),
            Some(Standing::NoChange)
        );
        assert_eq!(
            classify(
                "Ticket #5 k t was launched twice and nobody fixed it. Pick an owner or close it."
            ),
            Some(Standing::TicketLaunchedTwice)
        );
        assert_eq!(
            classify("node n1 reported blocked; how should it go on?"),
            None
        );
        assert_eq!(
            classify("gate failed after 4 automatic fixes and a rescue run"),
            None
        );
    }

    #[test]
    fn the_fence_standing_answer_stops_above_the_auto_widen_limit() {
        let files = |n: usize| -> Vec<String> { (0..n).map(|i| format!("core/f{i}.rs")).collect() };
        assert!(fence_answer(&files(AUTO_WIDEN_MAX + 1), &[]).is_none());
        let text = fence_answer(&files(2), &[]).expect("a small set is answered");
        assert!(text.contains("Widen this branch's paths to include the 2 files"));
        assert!(fence_answer(&files(2), &files(1)).is_none());
    }

    #[test]
    fn a_governance_file_gets_no_standing_widen_answer() {
        let mixed = vec!["core/src/a.rs".to_owned(), "nucleos.tests.yaml".to_owned()];
        assert!(fence_answer(&mixed, &[]).is_none());
        let cargo = vec!["core/src/a.rs".to_owned(), "core/Cargo.toml".to_owned()];
        assert!(fence_answer(&cargo, &[]).is_none());
    }

    #[test]
    fn a_file_a_working_sibling_declares_is_not_widened_but_a_finished_siblings_is() {
        let branches = [
            branch("a", "na", "parked", &["core/src/a/**"]),
            branch("b", "nb", "running", &["core/src/hooks/**"]),
            branch("c", "nc", "merged", &["core/src/done/**"]),
        ];
        let files = vec![
            "core/src/hooks/x.rs".to_owned(),
            "core/src/done/y.rs".to_owned(),
            "core/src/free/z.rs".to_owned(),
        ];
        let taken = owned_by_working_sibling(branches.iter(), "na", &files);
        assert_eq!(taken, vec!["core/src/hooks/x.rs".to_owned()]);
    }
}
