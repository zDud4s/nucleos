//! Conflicts in governance files, which no resolver run can finish.
//!
//! A PreToolUse hook refuses an edit to a governance file (`nucleos.tests.yaml`, a `.claude/skills/`
//! file, ...) unless an owner-approved ticket is bound to the tree, and a resolution tree has none:
//! an agent would find that out after hundreds of turns and leave the markers in. So the launcher
//! asks first. A conflict that touches such a file spends no attempt on an agent: its attempts are
//! marked spent, which hands it to the same escalation a resolver that gave up reaches
//! (`open_conflict_tickets`), and the owner is told in the feed which files need an approval.
//!
//! The approval is per ticket (`approve-paths`) and the resolution tree belongs to no ticket, so
//! there is no request to open for the resolver to wait on.

use crate::governance::classifier::approvable_relative_path;

/// PURE: the conflicted paths a resolution run is not allowed to edit.
pub(super) fn governed(conflicted: &[String]) -> Vec<String> {
    conflicted
        .iter()
        .filter(|path| approvable_relative_path(path).is_some())
        .cloned()
        .collect()
}

/// Gives the conflict to the owner without an agent attempt: marks its attempts spent so the
/// launcher and the retry release leave it alone and the conflict ticket opens, and says which files
/// are the reason. Returns `None`, like `skips::refuse_row`, so `launch_once` can return it.
pub(super) async fn escalate(
    pool: &sqlx::SqlitePool,
    candidate: &super::Candidate,
    files: &[String],
) -> Option<i64> {
    let spent = sqlx::query(
        "UPDATE vcs_requests SET resolution_attempts = ?
          WHERE id = ? AND status = 'escalated' AND resolution_attempts < ?",
    )
    .bind(super::MAX_RESOLUTION_ATTEMPTS)
    .bind(candidate.id)
    .bind(super::MAX_RESOLUTION_ATTEMPTS)
    .execute(pool)
    .await;
    if let Err(error) = spent {
        tracing::warn!(vcs_request_id = candidate.id, %error, "resolver: could not mark a governance conflict as given up");
    }
    let why = format!(
        "it conflicts in governance files a resolver cannot edit ({}); approve their paths on a ticket (approve-paths) and resolve by hand",
        files.join(", ")
    );
    super::skips::refuse_row(pool, candidate, &why).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_governance_files_are_picked_out() {
        let conflicted = [
            "core/src/main.rs".to_owned(),
            "nucleos.tests.yaml".to_owned(),
            ".claude/skills/x/SKILL.md".to_owned(),
        ];
        assert_eq!(
            governed(&conflicted),
            vec!["nucleos.tests.yaml", ".claude/skills/x/SKILL.md"]
        );
        assert!(governed(&["src/a.rs".to_owned()]).is_empty());
        assert!(governed(&[]).is_empty());
    }

    #[test]
    fn the_prompt_names_the_files_it_cannot_edit() {
        let facts = super::super::prompt::Facts {
            conflicted: vec!["src/a.rs".to_owned(), "nucleos.tests.yaml".to_owned()],
            ..Default::default()
        };
        let text = super::super::prompt::resolution_prompt("feat/x", "master", &facts, None);
        assert!(text.contains("CANNOT edit"), "{text}");
        assert!(text.contains("nucleos.tests.yaml"), "{text}");
        let plain = super::super::prompt::Facts {
            conflicted: vec!["src/a.rs".to_owned()],
            ..Default::default()
        };
        let text = super::super::prompt::resolution_prompt("feat/x", "master", &plain, None);
        assert!(!text.contains("CANNOT edit"), "{text}");
    }

    #[tokio::test]
    async fn a_governance_conflict_spends_its_attempts_and_is_set_aside() {
        let pool = crate::testdb::fresh_pool().await;
        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = crate::execution::vcs::Op::Merge {
            source: "feat/gov".into(),
            target: "master".into(),
        };
        let id =
            crate::execution::vcs::submit(&pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
                .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let candidate = super::super::Candidate {
            id,
            op: "merge".to_owned(),
            args: String::new(),
            project_id: "proj".to_owned(),
            project_root: "C:/repo".to_owned(),
            output_tail: None,
            resolution_attempts: 0,
        };

        let started = escalate(&pool, &candidate, &["nucleos.tests.yaml".to_owned()]).await;

        assert_eq!(started, None);
        let attempts: i64 =
            sqlx::query_scalar("SELECT resolution_attempts FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, super::super::MAX_RESOLUTION_ATTEMPTS);
        assert!(super::super::skips::active().contains(&id));
        let told: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM feed WHERE kind = 'vcs_resolution_skipped' AND summary LIKE '%nucleos.tests.yaml%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(told, 1);
    }
}
