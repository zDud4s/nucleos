//! Tests of the correction run's durable backoff (kind `fix`, key `<project_id>/<fix_branch>`): the
//! count and the wait a branch has earned survive a restart, i.e. a new handle on the same database.

use super::correction::{
    CORRECTION_BACKOFF, PendingCorrection, correction_key, correction_tries, forget_tries, may_try,
    record_failure,
};
use crate::backoff_store::{self, KIND_FIX};
use chrono::Utc;
use sqlx::SqlitePool;

fn row(branch: &str) -> PendingCorrection {
    PendingCorrection {
        project_id: "alpha".to_owned(),
        project_root: String::new(),
        target: "main".to_owned(),
        revert_merge_sha: None,
        revert_sha: None,
        fix_branch: branch.to_owned(),
        red_groups: "[]".to_owned(),
    }
}

#[test]
fn the_key_is_the_project_and_the_branch() {
    assert_eq!(correction_key(&row("fix/a-1234567")), "alpha/fix/a-1234567");
}

#[tokio::test]
async fn a_failure_counts_up_waits_and_is_forgotten_when_the_run_opens() {
    let pool = crate::testdb::fresh_pool().await;
    let r = row("fix/a-1234567");
    assert!(may_try(
        correction_tries(&pool, &r).await.as_ref(),
        Utc::now()
    ));

    assert_eq!(record_failure(&pool, &r).await, 1);
    assert_eq!(record_failure(&pool, &r).await, 2);
    let state = correction_tries(&pool, &r).await.unwrap();
    assert_eq!(state.attempts, 2);
    assert!(
        !may_try(Some(&state), Utc::now()),
        "waiting out the backoff"
    );

    forget_tries(&pool, &r).await;
    assert!(correction_tries(&pool, &r).await.is_none());
}

#[tokio::test]
async fn a_fix_backoff_survives_a_restart() {
    let pool = crate::testdb::fresh_shared_pool().await;
    let r = row("fix/b-7654321");
    let before = Utc::now();
    record_failure(&pool, &r).await;
    assert_eq!(record_failure(&pool, &r).await, 2);
    let stored = backoff_store::get(&pool, KIND_FIX, &correction_key(&r))
        .await
        .unwrap()
        .unwrap();

    let file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let reopened = SqlitePool::connect(&format!("sqlite://{file}"))
        .await
        .unwrap();

    let after = correction_tries(&reopened, &r).await.unwrap();
    assert_eq!(
        after, stored,
        "the same count and the same next-allowed time"
    );
    assert_eq!(after.attempts, 2);
    assert!(
        after.next_allowed_at >= before + chrono::Duration::from_std(CORRECTION_BACKOFF).unwrap()
    );
    assert!(!may_try(Some(&after), Utc::now()), "still waiting");
    assert_eq!(record_failure(&reopened, &r).await, 3, "the streak goes on");
    reopened.close().await;
}
