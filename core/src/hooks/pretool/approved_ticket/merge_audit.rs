//! What the hook records about a merge of `nucleos.tests.yaml`: what each side added when a
//! resolution passes, and the reasons when the merge is left to an owner.

use super::*;
use crate::hooks::pretool::additive_claims::{Merged, TEST_MAP, reasons_text};
use crate::tests_map_merge::{Reason, audit_summary};

/// The tree the run works in, or `none`.
async fn tree_of(state: &AppState, run_id: i64) -> String {
    sqlx::query_scalar::<_, String>("SELECT root_id FROM work_nodes WHERE run_id = ?")
        .bind(run_id.to_string())
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "none".to_owned())
}

/// The audit text of an accepted resolution, which the caller writes to the feed.
pub(super) async fn resolved(state: &AppState, run_id: i64, merged: &Merged) -> String {
    let tree = tree_of(state, run_id).await;
    let base = merged.base_sha.as_deref().unwrap_or("none");
    let from_ours = audit_summary(&[("from_ours", &merged.from_ours)]);
    let from_theirs = audit_summary(&[("from_theirs", &merged.from_theirs)]);
    tracing::info!(
        run_id,
        %tree,
        path = TEST_MAP,
        origin = "hook",
        base_sha = base,
        ours_sha = %merged.ours_sha,
        theirs_sha = %merged.theirs_sha,
        %from_ours,
        %from_theirs,
        "tests-map-merge: auto-resolved"
    );
    let sides = audit_summary(&[
        ("from_theirs", &merged.from_theirs),
        ("from_ours", &merged.from_ours),
    ]);
    format!(
        "merge resolution keeping both sides (origin hook, tree {tree}, base {base}, ours {}, \
         theirs {}) {sides}",
        merged.ours_sha, merged.theirs_sha
    )
}

/// Feed kind of a merge left to the owner: the tree notice the app and the routing already read.
const NEEDS_OWNER_KIND: &str = "tree_needs_owner";

/// Records why a merge was not resolved automatically, once per run and set of reasons: the line
/// notifies the owner, and a run may retry the same edit.
pub(super) async fn needs_owner(state: &AppState, run_id: i64, reasons: &[Reason]) {
    let tree = tree_of(state, run_id).await;
    let why = reasons_text(reasons);
    tracing::info!(
        run_id,
        %tree,
        path = TEST_MAP,
        origin = "hook",
        reasons = %why,
        "tests-map-merge: needs the owner"
    );
    let summary = format!(
        "merge of {TEST_MAP} needs the owner (origin hook, run {run_id}, tree {tree}): {why}"
    );
    let recorded: Result<i64, _> =
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = ? AND summary = ?")
            .bind(NEEDS_OWNER_KIND)
            .bind(&summary)
            .fetch_one(&state.pool)
            .await;
    if recorded.is_ok_and(|count| count > 0) {
        return;
    }
    let _ = crate::feed::append(
        &state.pool,
        None,
        NEEDS_OWNER_KIND,
        &summary,
        Some(run_id),
        Some(&crate::feed::run_subject(&state.pool, run_id).await),
    )
    .await;
}
