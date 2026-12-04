//! The durable per-node count of boot relaunches. A daemon that dies and starts again relaunches
//! every in-flight node; a node whose run kills the daemon (or itself) on every start would then be
//! relaunched for ever. Each boot relaunch is counted in `boot_relaunches`; past [`CAP`] the next
//! boot leaves the node alone and asks the owner, once.
//!
//! The count goes back to 0 only when the node made real progress (its context peak grew past the
//! mark kept with the count) or the owner answered (`decisions::last_owner_answer_seq` moved).

use sqlx::SqlitePool;

use super::decisions;
use super::open::now;

/// Boot relaunches a node may spend without progress or an owner answer; the next boot is refused.
pub const CAP: i64 = 3;

type Row = (i64, i64, i64, Option<String>, Option<String>);

async fn read(pool: &SqlitePool, node_id: &str) -> Result<Option<Row>, String> {
    sqlx::query_as(
        "SELECT count, peak_seen, answer_seq, last_key, decision_id FROM boot_relaunches \
         WHERE node_id = ?",
    )
    .bind(node_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())
}

/// The boot relaunches `node_id` has spent, as stored (0 for a node never relaunched at boot).
pub async fn count(pool: &SqlitePool, node_id: &str) -> Result<i64, String> {
    Ok(read(pool, node_id).await?.map_or(0, |row| row.0))
}

async fn peak_of(pool: &SqlitePool, node_id: &str) -> Result<i64, String> {
    let peak: Option<Option<i64>> =
        sqlx::query_scalar("SELECT context_peak FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(peak.flatten().unwrap_or(0))
}

/// What a boot may do with a node.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Relaunch it; the relaunch is now counted (or was already, for a replayed key).
    Relaunch,
    /// The cap is spent. Whether the owner was already asked.
    Capped { asked: bool },
}

async fn admit(pool: &SqlitePool, node_id: &str, key: &str) -> Result<Verdict, String> {
    let peak = peak_of(pool, node_id).await?;
    let answer_seq = decisions::last_owner_answer_seq(pool, node_id).await?;
    let (mut spent, seen_peak, seen_answer, mut last_key, mut decision) =
        read(pool, node_id).await?.unwrap_or_default();
    if peak > seen_peak || answer_seq > seen_answer {
        spent = 0;
        decision = None;
    }
    let verdict = if last_key.as_deref() == Some(key) {
        // A second pass over the same relaunch (the sweep and the boot racing): not a new boot.
        Verdict::Relaunch
    } else if spent >= CAP {
        Verdict::Capped {
            asked: decision.is_some(),
        }
    } else {
        spent += 1;
        last_key = Some(key.to_owned());
        Verdict::Relaunch
    };
    sqlx::query(
        "INSERT INTO boot_relaunches \
             (node_id, count, peak_seen, answer_seq, last_key, decision_id, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (node_id) DO UPDATE SET count = excluded.count, \
             peak_seen = excluded.peak_seen, answer_seq = excluded.answer_seq, \
             last_key = excluded.last_key, decision_id = excluded.decision_id, \
             updated_at = excluded.updated_at",
    )
    .bind(node_id)
    .bind(spent)
    .bind(peak.max(seen_peak))
    .bind(answer_seq.max(seen_answer))
    .bind(last_key)
    .bind(decision)
    .bind(now())
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(verdict)
}

/// The question asked when the cap stopped the boot relaunch of `node_id`.
fn question(node_id: &str) -> String {
    format!(
        "Node {node_id} was not started again: the daemon has already relaunched it {CAP} times \
         at boot with no progress in between. Say how the node should go on."
    )
}

/// Called by the boot relaunch before it starts `node_id` under `key`. `None`: go ahead, and the
/// relaunch is now counted. `Some(reason)`: do not relaunch; the owner has been asked, once per
/// node however many boots follow. A store that cannot be read lets the relaunch through.
pub(super) async fn gate(pool: &SqlitePool, node_id: &str, key: &str) -> Option<String> {
    let verdict = match admit(pool, node_id, key).await {
        Ok(verdict) => verdict,
        Err(error) => {
            tracing::warn!(node_id, %error, "boot relaunch counter unreadable; relaunching");
            return None;
        }
    };
    let Verdict::Capped { asked } = verdict else {
        return None;
    };
    if !asked && let Err(error) = raise(pool, node_id).await {
        tracing::warn!(node_id, %error, "could not ask the owner about a capped node");
    }
    Some(format!(
        "it was already relaunched {CAP} times at boot without progress"
    ))
}

async fn raise(pool: &SqlitePool, node_id: &str) -> Result<(), String> {
    let tree: Option<Option<String>> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(tree) = tree.flatten() else {
        return Ok(());
    };
    let asked = decisions::park_or_ask(pool, &tree, node_id, &question(node_id))
        .await
        .map_err(|e| e.to_string())?;
    // Whether this call minted the decision or an already parked branch answered None, the node is
    // now marked as asked: the next boot raises nothing.
    let id = asked.map_or_else(|| "existing".to_owned(), |decision| decision.id);
    sqlx::query("UPDATE boot_relaunches SET decision_id = ? WHERE node_id = ?")
        .bind(id)
        .bind(node_id)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::relaunch::{StoredLaunch, save_launch};
    use crate::tree_job::store::{self, TreeJob};

    const JOB: &str = "boot-job";
    const NODE: &str = "boot-node";
    const ROOT: &str = "boot-root";
    const CREATED: &str = "2026-11-25T00:00:00+00:00";

    async fn seed(pool: &SqlitePool) {
        let mut manifest = Manifest::new(JOB, "feat/boot", "Boot it", "C:/nowhere", &[]);
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: ROOT.to_owned(),
                project_id: None,
                feature_branch: Some("feat/boot".to_owned()),
                goal: "Boot it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: CREATED.to_owned(),
                updated_at: CREATED.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, ?, 1, 'orchestrator', 't', 'g', 'running', ?, ?, ?)",
        )
        .bind(NODE)
        .bind(ROOT)
        .bind(JOB)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn boot(pool: &SqlitePool, n: usize) -> Option<String> {
        gate(pool, NODE, &format!("resume-{n}")).await
    }

    async fn decision_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ?")
            .bind(NODE)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn boot_counter_survives_a_restart() {
        let pool = crate::testdb::fresh_shared_pool().await;
        seed(&pool).await;
        assert!(boot(&pool, 1).await.is_none());
        assert!(boot(&pool, 2).await.is_none());

        // A new handle on the same database file: the daemon after a restart.
        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let reopened = SqlitePool::connect(&format!("sqlite://{file}"))
            .await
            .unwrap();

        assert_eq!(count(&reopened, NODE).await.unwrap(), 2);
        assert!(boot(&reopened, 3).await.is_none());
        assert!(
            boot(&reopened, 4).await.is_some(),
            "the 4th boot is refused"
        );
        reopened.close().await;
    }

    #[tokio::test]
    async fn boot_cap_stops_the_fourth_relaunch_and_asks_once() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool).await;
        for n in 1..=3 {
            assert!(boot(&pool, n).await.is_none(), "boot {n} relaunches");
        }
        for n in 4..=7 {
            assert!(boot(&pool, n).await.is_some(), "boot {n} is refused");
        }

        assert_eq!(count(&pool, NODE).await.unwrap(), CAP);
        assert_eq!(
            decision_rows(&pool).await,
            1,
            "one decision over repeated boots"
        );
    }

    #[tokio::test]
    async fn boot_counter_does_not_count_a_replayed_key_twice() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool).await;
        for _ in 0..5 {
            assert!(gate(&pool, NODE, "resume-9").await.is_none());
        }
        assert_eq!(count(&pool, NODE).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn boot_counter_resets_on_progress() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool).await;
        for n in 1..=3 {
            assert!(boot(&pool, n).await.is_none());
        }
        sqlx::query("UPDATE work_nodes SET context_peak = 5000 WHERE id = ?")
            .bind(NODE)
            .execute(&pool)
            .await
            .unwrap();

        assert!(
            boot(&pool, 4).await.is_none(),
            "progress gave a fresh allowance"
        );
        assert_eq!(count(&pool, NODE).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn boot_counter_resets_on_an_owner_answer_not_an_automatic_one() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool).await;
        for n in 1..=3 {
            assert!(boot(&pool, n).await.is_none());
        }
        assert!(boot(&pool, 4).await.is_some());
        let asked: String = sqlx::query_scalar("SELECT id FROM decisions WHERE node_id = ?")
            .bind(NODE)
            .fetch_one(&pool)
            .await
            .unwrap();
        save_launch(
            &pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: format!("decision-{asked}"),
                prompt: "p".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();

        // An automatic answer hands nothing back.
        sqlx::query("UPDATE decisions SET status = 'answered', origin = 'auto' WHERE id = ?")
            .bind(&asked)
            .execute(&pool)
            .await
            .unwrap();
        assert!(boot(&pool, 5).await.is_some(), "still capped");

        // The owner's does.
        sqlx::query("UPDATE decisions SET origin = 'shell' WHERE id = ?")
            .bind(&asked)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            boot(&pool, 6).await.is_none(),
            "the owner answered: a fresh allowance"
        );
        assert_eq!(count(&pool, NODE).await.unwrap(), 1);
    }
}
