//! Who answered when a machine did (diagramas vivos D3): the data behind the "answered by" marks.
//!
//! Two sources hold an answer: tree `decisions` (the `origin` column) and `chat_asks` (the
//! `answered_by` column). Both are folded into one closed set of answerers, so the shell never has
//! to know the raw strings. An answer by a person is not listed here: only machines are.

use serde::Serialize;

/// The machine that answered. `AutoResolve` is the tree's own orchestrator (`auto`, `driver`) and
/// the resolver; `AutoDefault` is the default taken when nobody answered in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Answerer {
    Judge,
    AutoDefault,
    AutoResolve,
    Selector,
}

/// Which table the answer sits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Decision,
    ChatAsk,
}

/// A machine's answer to a decision, or to a chat ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineAnswer {
    pub source: Source,
    pub id: String,
    pub by: Answerer,
    pub at: Option<String>,
}

/// The machine behind a raw `origin` / `answered_by` string; `None` for a person, the agent that
/// asked, or anything this does not know (an unknown string is never guessed to be a machine).
pub fn classify(raw: &str) -> Option<Answerer> {
    match raw {
        "judge" => Some(Answerer::Judge),
        "auto_default" => Some(Answerer::AutoDefault),
        "auto" | "driver" | "resolver" => Some(Answerer::AutoResolve),
        "selector" => Some(Answerer::Selector),
        _ => None,
    }
}

/// The machine answers, newest first, at most `limit`.
pub async fn list_machine_answers(
    pool: &sqlx::SqlitePool,
    limit: i64,
) -> sqlx::Result<Vec<MachineAnswer>> {
    let decisions: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, origin, answered_at FROM decisions
          WHERE status = 'answered' AND origin IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let asks: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, answered_by, resolved_at FROM chat_asks
          WHERE status = 'answered' AND answered_by IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut all: Vec<MachineAnswer> = Vec::new();
    for (source, rows) in [(Source::Decision, decisions), (Source::ChatAsk, asks)] {
        for (id, raw, at) in rows {
            if let Some(by) = raw.as_deref().and_then(classify) {
                all.push(MachineAnswer { source, id, by, at });
            }
        }
    }
    all.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
    all.truncate(limit.max(0) as usize);
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_machine_origin_has_one_answerer_and_a_person_has_none() {
        assert_eq!(classify("judge"), Some(Answerer::Judge));
        assert_eq!(classify("auto_default"), Some(Answerer::AutoDefault));
        assert_eq!(classify("auto"), Some(Answerer::AutoResolve));
        assert_eq!(classify("driver"), Some(Answerer::AutoResolve));
        assert_eq!(classify("selector"), Some(Answerer::Selector));
        assert_eq!(classify("agent"), None);
        assert_eq!(classify("owner"), None);
    }

    #[test]
    fn auto_default_origin_is_the_one_the_tree_writes() {
        assert_eq!(classify("auto_default"), Some(Answerer::AutoDefault));
    }

    #[tokio::test]
    async fn a_machine_answer_is_listed_from_decisions_and_asks_and_a_person_is_not() {
        let pool = crate::testdb::fresh_pool().await;
        for (id, origin, at) in [
            ("d-judge", "judge", "2026-12-01T10:00:00Z"),
            ("d-owner", "owner", "2026-12-01T11:00:00Z"),
        ] {
            sqlx::query(
                "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status, answered_at)
                 VALUES (?, 't', 'n', 'q', 'a', ?, ?, 'answered', ?)",
            )
            .bind(id)
            .bind(origin)
            .bind(at)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO chat_asks (id, chat_id, run_id, tool, status, allowed, created_at, resolved_at, answered_by)
             VALUES ('a1', 'c', 1, 'Bash', 'answered', 1, '2026-12-01T09:00:00Z', '2026-12-01T12:00:00Z', 'selector')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let listed = list_machine_answers(&pool, 10).await.unwrap();

        let got: Vec<(&str, Answerer)> = listed.iter().map(|a| (a.id.as_str(), a.by)).collect();
        assert_eq!(
            got,
            vec![("a1", Answerer::Selector), ("d-judge", Answerer::Judge)]
        );
    }
}
