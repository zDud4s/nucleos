//! Spec backlog: a registry of spec files, their criteria, dependencies and owner questions.

mod accept;
pub(crate) use accept::{AnswerError, accept_ids, answer_one};
pub mod answer_check;
pub mod answered_in_spec;
pub mod answered_in_spec_host;
#[cfg(test)]
mod answered_in_spec_tests;
pub mod audit;
mod audit_memo;
mod audit_outcome;
mod auto_resume;
mod backoff;
mod cancel;
pub mod criteria;
mod daemon;
mod dep_path;
pub mod deps;
pub mod estado;
pub mod extract;
pub mod finish;
mod finish_claim;
mod finish_feed;
mod gate;
pub mod http;
pub mod model;
mod open_tree;
mod orphan_decision;
pub mod prompts;
mod rekey;
pub mod review;
pub mod scan;
mod scope_ticket;
mod stale_park_landed;
pub mod store;
mod stuck_audit;
pub mod test_proof;
pub mod triage;
pub mod triage_job;
pub mod triage_rules;
pub mod triage_rules_inherited;
pub mod verdict;

use sqlx::SqlitePool;

use crate::state::AppState;

pub struct Answered {
    pub question: String,
    pub reopened: Option<String>,
}

/// Records an owner's spec-question answer. Starting any follow-up work belongs to the caller.
pub async fn answer(
    pool: &SqlitePool,
    id: &str,
    text: &str,
    _origin: &str,
) -> Result<Answered, store::StoreError> {
    let (question, reopened) = store::answer_question(pool, id, text).await?;
    Ok(Answered {
        question: question.question,
        reopened: reopened.then_some(question.spec_id),
    })
}

/// Wakes a sweep after an owner answer reopens a spec. The answer already wrote the project's
/// finish intent in its own transaction, so a busy claim loses nothing: the sweep skips that project
/// and the periodic sweep takes it up once the claim is free.
pub fn relaunch_answered(state: AppState) {
    tokio::spawn(async move { finish::sweep_finishes(&state).await });
}

#[cfg(test)]
mod tests {
    async fn names(pool: &sqlx::SqlitePool, kind: &str) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type = ? AND name NOT LIKE 'sqlite_%'",
        )
        .bind(kind)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn spec_tables_have_no_foreign_keys() {
        let pool = crate::testdb::fresh_pool().await;
        for table in ["specs", "spec_criteria", "spec_deps", "spec_questions"] {
            let fks: Vec<(String,)> =
                sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_list(?)")
                    .bind(table)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert!(fks.is_empty(), "{table} must not reference {fks:?}");
        }
    }

    #[tokio::test]
    async fn migration_0264_creates_tables_and_indexes() {
        let pool = crate::testdb::fresh_pool().await;

        let tables = names(&pool, "table").await;
        for table in ["specs", "spec_criteria", "spec_deps", "spec_questions"] {
            assert!(tables.iter().any(|t| t == table), "missing table {table}");
        }
        let indexes = names(&pool, "index").await;
        for index in [
            "specs_project_path",
            "specs_status",
            "spec_criteria_spec_ordinal",
            "spec_deps_depends_on",
            "spec_questions_spec_status",
        ] {
            assert!(indexes.iter().any(|i| i == index), "missing index {index}");
        }
        assert!(
            names(&pool, "view")
                .await
                .iter()
                .any(|v| v == "owner_decisions")
        );

        // The view lists a spec question with its origin.
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, created_at) \
             VALUES ('q1', 's1', 'Which port?', '2026-10-30T10:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let row: (String, String, String) =
            sqlx::query_as("SELECT origin, id, status FROM owner_decisions")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row, ("spec_question".into(), "q1".into(), "open".into()));

        // The same view lists a tree decision (0263), so the owner has one list.
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, at, status) \
             VALUES ('d1', 't1', 'n1', 'Park?', '2026-10-30T11:00:00+00:00', 'open')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut origins: Vec<(String, String)> =
            sqlx::query_as("SELECT origin, id FROM owner_decisions")
                .fetch_all(&pool)
                .await
                .unwrap();
        origins.sort();
        assert_eq!(
            origins,
            vec![
                ("spec_question".to_owned(), "q1".to_owned()),
                ("tree_decision".to_owned(), "d1".to_owned()),
            ]
        );

        // A dependency source outside the closed vocabulary is refused.
        let bad = sqlx::query(
            "INSERT INTO spec_deps (spec_id, depends_on, source) VALUES ('a', 'b', 'guess')",
        )
        .execute(&pool)
        .await;
        assert!(bad.is_err());
    }
}
