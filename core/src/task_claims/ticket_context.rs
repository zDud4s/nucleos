//! The context block of one ticket: what a session
//! or run that was handed the ticket needs to work it, and nothing about other tickets. `render`,
//! `status_label` and `done_hint` are pure; `block` only adds the read of the last reports and of the
//! post-merge gate's correction run. `offers::route` appends it to
//! the offer notice of a run, the one place a run hears about a ticket (`take_run_notices`).

use sqlx::SqlitePool;

use super::{HolderKind, MASTER_RED_KEY, Status, TaskRow};

/// How many of the latest reports the block quotes.
pub const REPORT_LIMIT: usize = 3;
/// Characters kept of each quoted report.
pub const REPORT_CHARS: usize = 400;

/// What "done" means for a ticket key: the sentence that tells the holder when to close it.
pub fn done_hint(key: &str) -> &'static str {
    if key.starts_with("conflict:") {
        "merge src->dst is clean"
    } else if key.starts_with("direct-write:") {
        "path restored or accepted by the owner"
    } else if key.starts_with("ci-red:") {
        "CI is green"
    } else if key == MASTER_RED_KEY || key.starts_with("test:") || key.starts_with("file:") {
        "verify is green"
    } else {
        "task_done when resolved"
    }
}

/// `text` cut to `max` characters, with an ellipsis when something was dropped.
fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

fn held_by_postgate(task: &TaskRow) -> bool {
    task.status == Status::Claimed && task.holder_kind == Some(HolderKind::Postgate)
}

/// The status shown for `task`. A claim of the post-merge gate also says so, with its correction run
/// `fix_run_id` when there is one (NULL and 0 are none yet): landed when the incident's
/// `correction_landed` names that run, else running. Any other ticket shows its bare status.
pub fn status_label(task: &TaskRow, fix_run_id: Option<i64>) -> String {
    if !held_by_postgate(task) {
        return task.status.as_str().to_owned();
    }
    let Some(run) = fix_run_id.filter(|run| *run != 0) else {
        return "claimed by postgate".to_owned();
    };
    let landed = task
        .detail
        .get("correction_landed")
        .and_then(serde_json::Value::as_i64);
    let state = if landed == Some(run) {
        "landed, awaiting green"
    } else {
        "running"
    };
    format!("claimed by postgate, correction run {run} ({state})")
}

/// The correction run of `task`'s project, read only for a claim of the post-merge gate. Fail-open:
/// a read error is no run.
pub async fn correction_run(pool: &SqlitePool, task: &TaskRow) -> Option<i64> {
    if !held_by_postgate(task) {
        return None;
    }
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT fix_run_id FROM postgate_state WHERE project_id = ?",
    )
    .bind(&task.project_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// The block for `task` with its newest reports first (`reports` is cut to [`REPORT_LIMIT`]).
pub fn render(task: &TaskRow, reports: &[String]) -> String {
    render_with_status(task, reports, &status_label(task, None))
}

fn render_with_status(task: &TaskRow, reports: &[String], status: &str) -> String {
    let mut out = format!(
        "Ticket #{} `{}`: {} [{}]",
        task.id, task.key, task.title, status
    );
    for (label, paths) in [("guard", &task.guard_paths), ("hint", &task.hint_paths)] {
        if !paths.is_empty() {
            out.push_str(&format!("\n{label} paths: {}", paths.join(", ")));
        }
    }
    for report in reports.iter().take(REPORT_LIMIT) {
        out.push_str(&format!("\nreport: {}", clip(report, REPORT_CHARS)));
    }
    out.push_str(&format!(
        "\ndone when: {}",
        done_hint(&task.key.to_string())
    ));
    out
}

/// The block for `task`, reading its newest reports.
pub async fn block(pool: &SqlitePool, task: &TaskRow) -> sqlx::Result<String> {
    let reports: Vec<String> = sqlx::query_scalar(
        "SELECT detail FROM task_claim_reports WHERE task_id = ? AND detail != ''
         ORDER BY id DESC LIMIT ?",
    )
    .bind(task.id)
    .bind(REPORT_LIMIT as i64)
    .fetch_all(pool)
    .await?;
    let status = status_label(task, correction_run(pool, task).await);
    Ok(render_with_status(task, &reports, &status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{TaskKind, store, testing};
    use chrono::Utc;

    #[test]
    fn done_hint_per_key_family() {
        assert_eq!(done_hint("conflict:a->b"), "merge src->dst is clean");
        assert_eq!(
            done_hint("direct-write:core/x"),
            "path restored or accepted by the owner"
        );
        assert_eq!(done_hint("ci-red:main"), "CI is green");
        for key in ["master-red", "test:a::b", "file:core/a.rs"] {
            assert_eq!(done_hint(key), "verify is green", "{key}");
        }
        assert_eq!(done_hint("migration:x"), "task_done when resolved");
    }

    #[test]
    fn clip_keeps_short_text_and_cuts_long_text_on_a_char_boundary() {
        assert_eq!(clip("  short ", 400), "short");
        let long = "é".repeat(500);
        let cut = clip(&long, REPORT_CHARS);
        assert_eq!(cut.chars().count(), REPORT_CHARS + 3);
        assert!(cut.ends_with("..."));
    }

    async fn ticket(pool: &SqlitePool, key: &str, with_paths: bool) -> TaskRow {
        let mut new = testing::new_task(key, TaskKind::Declared);
        new.title = "the title".to_owned();
        if with_paths {
            new.guard_paths = vec!["core/a.rs".to_owned()];
            new.hint_paths = vec!["core/b.rs".to_owned()];
        }
        store::create_or_adopt_open(pool, "alpha", new, Utc::now())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn block_carries_identity_paths_done_hint_and_only_the_last_three_reports() {
        let pool = crate::testdb::fresh_pool().await;
        let task = ticket(&pool, "file:core/a.rs", true).await;
        for n in 1..=4 {
            let detail = if n == 4 {
                "x".repeat(900)
            } else {
                format!("report {n}")
            };
            sqlx::query(
                "INSERT INTO task_claim_reports (task_id, reporter_kind, reporter_id, at, detail)
                 VALUES (?, 'session', 's', 't', ?)",
            )
            .bind(task.id)
            .bind(detail)
            .execute(&pool)
            .await
            .unwrap();
        }
        let text = block(&pool, &task).await.unwrap();
        assert!(
            text.contains(&format!("#{} `file:core/a.rs`: the title [open]", task.id)),
            "{text}"
        );
        assert!(text.contains("guard paths: core/a.rs"), "{text}");
        assert!(text.contains("hint paths: core/b.rs"), "{text}");
        assert!(text.contains("done when: verify is green"), "{text}");
        assert!(!text.contains("report 1"), "only the last three: {text}");
        assert!(
            text.contains("report 2") && text.contains("report 3"),
            "{text}"
        );
        assert!(
            text.contains(&format!("{}...", "x".repeat(REPORT_CHARS))),
            "{text}"
        );
        assert!(!text.contains(&"x".repeat(REPORT_CHARS + 1)), "{text}");
    }

    #[tokio::test]
    async fn the_master_red_block_names_holder_and_correction_run() {
        let pool = crate::testdb::fresh_pool().await;
        let mut task = testing::row("master-red", 7);
        task.status = Status::Claimed;
        task.holder_kind = Some(HolderKind::Postgate);
        task.holder_id = Some("alpha".to_owned());
        // A stale value from an earlier run reads as running.
        task.detail = serde_json::json!({ "correction_landed": 4 });

        let text = block(&pool, &task).await.unwrap();
        assert!(text.contains("[claimed by postgate]"), "{text}");

        sqlx::query(
            "INSERT INTO postgate_state (project_id, target, fix_run_id)
             VALUES ('alpha', 'master', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let text = block(&pool, &task).await.unwrap();
        assert!(text.contains("[claimed by postgate]"), "{text}");

        sqlx::query("UPDATE postgate_state SET fix_run_id = 5")
            .execute(&pool)
            .await
            .unwrap();
        let text = block(&pool, &task).await.unwrap();
        assert!(
            text.contains("[claimed by postgate, correction run 5 (running)]"),
            "{text}"
        );

        task.detail = serde_json::json!({ "correction_landed": 5 });
        let text = block(&pool, &task).await.unwrap();
        assert!(
            text.contains("[claimed by postgate, correction run 5 (landed, awaiting green)]"),
            "{text}"
        );

        sqlx::query("DROP TABLE postgate_state")
            .execute(&pool)
            .await
            .unwrap();
        let text = block(&pool, &task).await.unwrap();
        assert!(text.contains("[claimed by postgate]"), "{text}");
    }

    #[tokio::test]
    async fn a_ticket_without_paths_or_reports_has_only_the_header_and_done_line() {
        let pool = crate::testdb::fresh_pool().await;
        let task = ticket(&pool, "migration:x", false).await;
        let text = block(&pool, &task).await.unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.ends_with("done when: task_done when resolved"),
            "{text}"
        );
    }
}
