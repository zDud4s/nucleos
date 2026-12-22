//! The feed lines a finish writes: how each spec ended, and why a finish could not run.

use sqlx::SqlitePool;

use super::finish::FinishReport;
use super::store;

/// Says on the feed how each spec ended in this run; one line per spec, none for a spec that was
/// already done. A feed that cannot be written to only warns: the finish itself is not undone.
pub(super) async fn announce(pool: &SqlitePool, report: &FinishReport) {
    let ended = report.done.iter().map(|id| (id, "spec_done")).chain(
        report
            .needs_owner
            .iter()
            .chain(&report.refused)
            .chain(&report.blocked)
            .map(|id| (id, "spec_blocked")),
    );
    for (id, kind) in ended {
        let spec = match store::get_spec(pool, id).await {
            Ok(spec) => spec,
            Err(error) => {
                tracing::warn!(%error, spec_id = %id, "could not read a spec to announce it");
                None
            }
        };
        let title = spec
            .as_ref()
            .map_or(id.as_str(), |spec| spec.title.as_str());
        let summary = if kind == "spec_done" {
            format!("Spec done: {title}")
        } else {
            let reason = if report.refused.contains(id) {
                "its branch is the integration branch, so no tree was started".to_owned()
            } else {
                spec.as_ref()
                    .and_then(|spec| spec.status_reason.clone())
                    .unwrap_or_else(|| "it did not finish".to_owned())
            };
            format!("Spec not finished: {title} ({reason})")
        };
        post_feed(pool, kind, &summary, id).await;
    }
}

/// One feed line; a failure only warns.
async fn post_feed(pool: &SqlitePool, kind: &str, summary: &str, subject: &str) {
    let result = sqlx::query(
        "INSERT INTO feed (kind, summary, run_id, subject, created_at) VALUES (?, ?, NULL, ?, ?)",
    )
    .bind(kind)
    .bind(summary)
    .bind(subject)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, kind, "could not write a spec feed line");
    }
}

/// Writes the feed line the owner sees when a finish could not even run.
pub async fn announce_failure(pool: &SqlitePool, subject: &str, error: &str) {
    post_feed(pool, "spec_blocked", error, subject).await;
}
