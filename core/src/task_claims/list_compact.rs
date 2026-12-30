//! The compact `task_list`. The full listing was ~119k chars on 132 tasks, so by default it answers with
//! the incidents only, one short line each. `detail`, `id` and `include` give the rest.
//!
//! The shell's `GET /projects/{id}/tasks` keeps the full listing (`http::tasks::list_tasks`): this is
//! only what `POST /tasks/list`, the MCP tool's route, answers.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{HolderKind, Status, TaskKind, TaskRow, store, ticket_context};

/// A line of the compact listing never exceeds this many characters.
pub const LINE_MAX_CHARS: usize = 160;
/// Lines (or detailed tasks) shown when the caller gives no `limit`.
pub const DEFAULT_LIMIT: usize = 50;
/// A task's `detail` is cut to this many characters in a detailed answer.
pub const DETAIL_MAX_CHARS: usize = 2_000;

type Now = chrono::DateTime<chrono::Utc>;

/// What the caller asked for. Every field is optional on the wire.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct CompactQuery {
    /// Full rows instead of one line each.
    #[serde(default)]
    pub detail: bool,
    /// Only this task, as a full row (parked ones included).
    pub id: Option<i64>,
    /// Comma-separated extras: `tasks` adds the declared tasks, `parked` the parked tickets.
    pub include: Option<String>,
    /// At most this many lines / rows (default 50).
    pub limit: Option<usize>,
}

impl CompactQuery {
    fn includes(&self, word: &str) -> bool {
        self.include
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(word))
    }
}

/// The unresolved tasks of a project, compacted. A database error is the caller's to map.
pub async fn list_compact(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    query: &CompactQuery,
    now: Now,
) -> sqlx::Result<Value> {
    let rows = store::list_live(pool, project_id, now).await?;
    // One correction run per project, so one read serves every row; none without a postgate claim.
    let mut fix_run_id = None;
    for row in &rows {
        fix_run_id = ticket_context::correction_run(pool, row).await;
        if fix_run_id.is_some() {
            break;
        }
    }
    Ok(compact_with_run(project_id, &rows, query, fix_run_id, now))
}

/// The pure half: `rows` in, the answer out.
pub fn compact(project_id: &str, rows: &[TaskRow], query: &CompactQuery, now: Now) -> Value {
    compact_with_run(project_id, rows, query, None, now)
}

fn compact_with_run(
    project_id: &str,
    rows: &[TaskRow],
    query: &CompactQuery,
    fix_run_id: Option<i64>,
    now: Now,
) -> Value {
    if let Some(id) = query.id {
        let tasks: Vec<Value> = rows
            .iter()
            .filter(|row| row.id == id)
            .map(|row| full_row(row, now))
            .collect();
        return json!({ "project_id": project_id, "tasks": tasks });
    }
    let with_tasks = query.includes("tasks");
    let with_parked = query.includes("parked");
    let selected: Vec<&TaskRow> = rows
        .iter()
        .filter(|row| with_tasks || row.kind == TaskKind::Incident)
        .filter(|row| with_parked || row.parked_at.is_none())
        .collect();
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).max(1);
    let shown = &selected[..selected.len().min(limit)];
    let more = selected.len() - shown.len();
    if query.detail {
        let tasks: Vec<Value> = shown.iter().map(|row| full_row(row, now)).collect();
        return json!({ "project_id": project_id, "tasks": tasks, "more": more });
    }
    let mut lines: Vec<String> = shown
        .iter()
        .map(|row| line_with_run(row, fix_run_id, now))
        .collect();
    if more > 0 {
        lines.push(format!("{more} more"));
    }
    json!({ "project_id": project_id, "lines": lines, "more": more })
}

/// `#id key status who age`, at most [`LINE_MAX_CHARS`] characters. `who` is the holder, or the
/// session the ticket is offered to, or `-`. A claim of the post-merge gate reads
/// `#id key claimed by postgate[, correction run N (state)] age`.
pub fn line(row: &TaskRow, now: Now) -> String {
    line_with_run(row, None, now)
}

fn line_with_run(row: &TaskRow, fix_run_id: Option<i64>, now: Now) -> String {
    if row.status == Status::Claimed && row.holder_kind == Some(HolderKind::Postgate) {
        let text = format!(
            "#{} {} {} {}",
            row.id,
            row.key.0,
            ticket_context::status_label(row, fix_run_id),
            age_label(&row.created_at, now)
        );
        return truncate_chars(&text, LINE_MAX_CHARS);
    }
    let who = match (row.holder(), &row.offered_to) {
        (Some(holder), _) => format!("{}:{}", holder.kind.as_str(), holder.id),
        (None, Some(offered)) => format!("offered:{}:{}", offered.kind.as_str(), offered.id),
        (None, None) => "-".to_owned(),
    };
    let text = format!(
        "#{} {} {} {} {}",
        row.id,
        row.key.0,
        row.status.as_str(),
        who,
        age_label(&row.created_at, now)
    );
    truncate_chars(&text, LINE_MAX_CHARS)
}

/// `5m`, `3h`, `2d`; `?` for a stamp that does not parse.
fn age_label(created_at: &str, now: Now) -> String {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(created_at) else {
        return "?".to_owned();
    };
    let seconds = (now - at.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match seconds {
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

/// The first `max` characters, ending in `…` when something was cut (the `…` counts).
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The whole row with its age, `detail` cut to [`DETAIL_MAX_CHARS`]. No `context`: that is the
/// expensive part of the old listing, and a session that wants it claims the task.
fn full_row(row: &TaskRow, now: Now) -> Value {
    let mut task = serde_json::to_value(row).unwrap_or(Value::Null);
    if let Some(fields) = task.as_object_mut() {
        let age = chrono::DateTime::parse_from_rfc3339(&row.created_at)
            .map(|at| (now - at.with_timezone(&chrono::Utc)).num_seconds().max(0))
            .unwrap_or(0);
        fields.insert("age_seconds".to_owned(), json!(age));
        if let Some(detail) = fields.get("detail") {
            let text = detail.to_string();
            if text.chars().count() > DETAIL_MAX_CHARS {
                let cut = truncate_chars(&text, DETAIL_MAX_CHARS);
                fields.insert("detail".to_owned(), Value::String(cut));
            }
        }
    }
    task
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{Holder, testing};

    fn now() -> Now {
        chrono::DateTime::parse_from_rfc3339("2026-10-26T03:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn incident(key: &str, id: i64) -> TaskRow {
        let mut row = testing::row(key, id);
        row.kind = TaskKind::Incident;
        row
    }

    fn fixture() -> Vec<TaskRow> {
        // 10 incidents and 122 declared tasks, each with a chunky detail like the real listing.
        let mut rows = Vec::new();
        for n in 0..10 {
            let mut row = incident(&format!("conflict:master->nucleos/run-{n}"), n);
            row.detail = json!({ "blob": "x".repeat(900) });
            rows.push(row);
        }
        for n in 10..132 {
            let mut row = testing::row(&format!("file:core/src/some/long/path/{n}.rs"), n);
            row.detail = json!({ "blob": "y".repeat(900) });
            rows.push(row);
        }
        rows
    }

    #[test]
    fn the_default_answer_is_the_incidents_only_one_line_each_and_small() {
        let answer = compact("alpha", &fixture(), &CompactQuery::default(), now());
        let lines = answer["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 10, "declared tasks stay out: {answer}");
        assert!(
            lines
                .iter()
                .all(|l| l.as_str().unwrap().contains("conflict:"))
        );
        assert!(
            answer.to_string().len() < 6_000,
            "{}",
            answer.to_string().len()
        );
    }

    #[test]
    fn a_line_has_id_key_status_who_and_age_within_the_limit() {
        // created_at in `testing::row` is 2026-10-22T00:00:00Z; `now()` is 4 days and 3 hours later.
        let mut row = incident("master-red", 7);
        row.status = Status::Claimed;
        row.holder_kind = Some(HolderKind::Session);
        row.holder_id = Some("s1".into());
        assert_eq!(line(&row, now()), "#7 master-red claimed session:s1 4d");

        let mut offered = incident("migration:x", 8);
        offered.offered_to = Some(Holder {
            kind: HolderKind::Session,
            id: "s2".into(),
            worktree: "/w".into(),
        });
        assert_eq!(
            line(&offered, now()),
            "#8 migration:x open offered:session:s2 4d"
        );
        assert_eq!(line(&incident("a", 1), now()), "#1 a open - 4d");

        let long = incident(&"k".repeat(500), 9);
        let text = line(&long, now());
        assert_eq!(text.chars().count(), LINE_MAX_CHARS);
        assert!(text.ends_with('…'));
    }

    #[tokio::test]
    async fn the_compact_line_names_postgate_and_its_correction_run() {
        let pool = crate::testdb::fresh_pool().await;
        let mut new = testing::new_task("master-red", TaskKind::Incident);
        new.detail = json!({ "correction_landed": 5 });
        let task = store::create_or_adopt_open(&pool, "alpha", new, chrono::Utc::now())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE task_claims SET status = 'claimed', holder_kind = 'postgate',
             holder_id = 'alpha' WHERE id = ?",
        )
        .bind(task.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO postgate_state (project_id, target, fix_run_id)
             VALUES ('alpha', 'master', 5)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let answer = list_compact(&pool, "alpha", &CompactQuery::default(), chrono::Utc::now())
            .await
            .unwrap();
        let text = answer["lines"][0].as_str().unwrap();
        assert!(
            text.contains(
                "master-red claimed by postgate, correction run 5 (landed, awaiting green)"
            ),
            "{text}"
        );
        assert!(text.chars().count() <= LINE_MAX_CHARS, "{text}");
    }

    #[test]
    fn more_than_the_limit_ends_in_an_n_more_line() {
        let rows: Vec<TaskRow> = (0..60)
            .map(|n| incident(&format!("conflict:a->b{n}"), n))
            .collect();
        let answer = compact("alpha", &rows, &CompactQuery::default(), now());
        let lines = answer["lines"].as_array().unwrap();
        assert_eq!(lines.len(), DEFAULT_LIMIT + 1);
        assert_eq!(lines[DEFAULT_LIMIT], "10 more");
        let few = CompactQuery {
            limit: Some(3),
            ..CompactQuery::default()
        };
        let answer = compact("alpha", &rows, &few, now());
        assert_eq!(answer["lines"].as_array().unwrap().len(), 4);
        assert_eq!(answer["more"], 57);
    }

    #[test]
    fn parked_tickets_are_hidden_until_asked_for() {
        let mut parked = incident("migration:p", 1);
        parked.parked_at = Some("2026-10-21T00:00:00Z".into());
        let rows = vec![parked, incident("master-red", 2)];
        let answer = compact("alpha", &rows, &CompactQuery::default(), now());
        assert_eq!(answer["lines"].as_array().unwrap().len(), 1);
        let with = CompactQuery {
            include: Some("parked".into()),
            ..CompactQuery::default()
        };
        let answer = compact("alpha", &rows, &with, now());
        assert_eq!(answer["lines"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn include_tasks_adds_the_declared_ones() {
        let query = CompactQuery {
            include: Some("tasks, parked".into()),
            ..CompactQuery::default()
        };
        let answer = compact("alpha", &fixture(), &query, now());
        assert_eq!(answer["lines"].as_array().unwrap().len(), DEFAULT_LIMIT + 1);
        assert_eq!(answer["more"], 132 - DEFAULT_LIMIT);
    }

    #[test]
    fn an_id_gives_that_one_row_with_a_truncated_detail_even_when_parked() {
        let mut row = incident("migration:p", 5);
        row.parked_at = Some("2026-10-21T00:00:00Z".into());
        row.detail = json!({ "blob": "z".repeat(5_000) });
        let rows = vec![row, incident("master-red", 6)];
        let query = CompactQuery {
            id: Some(5),
            ..CompactQuery::default()
        };
        let answer = compact("alpha", &rows, &query, now());
        let tasks = answer["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], 5);
        assert!(tasks[0]["age_seconds"].is_number());
        let detail = tasks[0]["detail"].as_str().expect("a cut detail is text");
        assert_eq!(detail.chars().count(), DETAIL_MAX_CHARS);
        let missing = CompactQuery {
            id: Some(99),
            ..CompactQuery::default()
        };
        assert!(
            compact("alpha", &rows, &missing, now())["tasks"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn detail_true_gives_full_rows_within_the_limit() {
        let query = CompactQuery {
            detail: true,
            limit: Some(2),
            ..CompactQuery::default()
        };
        let answer = compact("alpha", &fixture(), &query, now());
        assert_eq!(answer["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(answer["more"], 8);
        assert!(answer["tasks"][0]["key"].is_string());
    }

    #[tokio::test]
    async fn list_compact_reads_the_live_rows_of_the_project() {
        let pool = crate::testdb::fresh_pool().await;
        let answer = list_compact(&pool, "alpha", &CompactQuery::default(), chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(answer["lines"], json!([]));
        assert_eq!(answer["project_id"], "alpha");
    }
}
