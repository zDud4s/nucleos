//! A process-wide cache of parsed tree jobs for [`super::store::load`].
//!
//! Loading a job reads its row, up to 260 KB of manifest JSON, and parses it; the driver tick and the
//! decision tools do that for the same few jobs over and over. An entry here is valid while the
//! job's revision (`tree_job_rev.rev`, bumped by triggers on every insert and update of the row, so
//! it covers every writer) is the one it was parsed at: a hit costs one indexed read of a tiny table.
//!
//! One entry per job id. It also remembers which pool it came from (by the identity of the pool's
//! connect options, held weakly so the address cannot be reused while the entry lives): two databases
//! that happen to share a job id, as test databases do, never see each other's entry.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;

use super::store::{StoreError, TreeJob};

struct Entry {
    pool: Weak<SqliteConnectOptions>,
    rev: i64,
    job: Arc<TreeJob>,
}

static CACHE: LazyLock<Mutex<HashMap<String, Entry>>> = LazyLock::new(Mutex::default);

/// Past this many entries the cache is emptied rather than tracked: it is a speed-up, never state.
const MAX_ENTRIES: usize = 512;

fn lock() -> std::sync::MutexGuard<'static, HashMap<String, Entry>> {
    CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The cached job for `id` when its stored revision is still `rev`, as read from `pool`.
fn lookup(pool: &SqlitePool, id: &str, rev: i64) -> Option<Arc<TreeJob>> {
    let options = pool.connect_options();
    let cache = lock();
    let entry = cache.get(id)?;
    let same_pool = entry
        .pool
        .upgrade()
        .is_some_and(|held| Arc::ptr_eq(&held, &options));
    (same_pool && entry.rev == rev).then(|| Arc::clone(&entry.job))
}

fn remember(pool: &SqlitePool, id: &str, rev: i64, job: &TreeJob) {
    let mut cache = lock();
    if cache.len() >= MAX_ENTRIES && !cache.contains_key(id) {
        cache.clear();
    }
    cache.insert(
        id.to_owned(),
        Entry {
            pool: Arc::downgrade(&pool.connect_options()),
            rev,
            job: Arc::new(job.clone()),
        },
    );
}

/// [`super::store::load`] with the cache in front of the parse.
pub(super) async fn load(pool: &SqlitePool, id: &str) -> Result<Option<TreeJob>, StoreError> {
    // The counter outlives a deleted row (so a recreated id never repeats a revision), hence a hit
    // also needs the row itself to exist: the primary-key probe of `tree_jobs` reads no manifest.
    let rev: Option<i64> = sqlx::query_scalar(
        "SELECT r.rev FROM tree_job_rev r WHERE r.id = ? \
         AND EXISTS (SELECT 1 FROM tree_jobs j WHERE j.id = r.id)",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    if let Some(rev) = rev
        && let Some(hit) = lookup(pool, id, rev)
    {
        return Ok(Some((*hit).clone()));
    }
    // The revision and the row are read in one statement, so they describe the same version.
    let row: Option<(super::store::JobRow, Option<i64>)> =
        super::store::read_row_with_rev(pool, id).await?;
    let Some((row, rev)) = row else {
        return Ok(None);
    };
    let job = row.into_job()?;
    if let Some(rev) = rev {
        remember(pool, id, rev, &job);
    }
    Ok(Some(job))
}

#[cfg(test)]
mod tests {
    use super::super::model::Manifest;
    use super::super::store::{self, TreeJob};

    fn job(id: &str, root: &str, goal: &str) -> TreeJob {
        let mut manifest = Manifest::new(id, "feat/tree", goal, "C:/Projects/nucleos", &[]);
        manifest.state = "open".to_owned();
        TreeJob {
            id: id.to_owned(),
            root_node_id: root.to_owned(),
            project_id: Some("p".to_owned()),
            feature_branch: Some("feat/tree".to_owned()),
            goal: goal.to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: "2026-10-29T12:00:00+00:00".to_owned(),
            updated_at: "2026-10-29T12:00:00+00:00".to_owned(),
        }
    }

    async fn rev_of(pool: &sqlx::SqlitePool, id: &str) -> i64 {
        sqlx::query_scalar("SELECT rev FROM tree_job_rev WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_second_load_of_an_unchanged_job_is_served_from_the_cache() {
        let pool = crate::testdb::fresh_pool().await;
        let saved = job("c-1", "r-1", "one");
        store::save(&pool, &saved).await.unwrap();
        assert_eq!(
            store::load(&pool, "c-1").await.unwrap(),
            Some(saved.clone())
        );

        // Change the row, then put the revision back as the trigger bumped it: the cache must
        // answer from memory, not from the changed row, or it is not a cache.
        let before = rev_of(&pool, "c-1").await;
        sqlx::query("UPDATE tree_jobs SET goal = 'sneaky' WHERE id = 'c-1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE tree_job_rev SET rev = ? WHERE id = 'c-1'")
            .bind(before)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(store::load(&pool, "c-1").await.unwrap(), Some(saved));
    }

    #[tokio::test]
    async fn every_kind_of_write_to_the_row_shows_at_the_next_load() {
        let pool = crate::testdb::fresh_pool().await;
        let saved = job("c-2", "r-2", "one");
        store::save(&pool, &saved).await.unwrap();
        store::load(&pool, "c-2").await.unwrap();

        // `store::update`.
        let mut changed = saved.clone();
        changed.manifest.state = "parked".to_owned();
        changed.state = "parked".to_owned();
        changed.updated_at = "2026-10-30T12:00:00+00:00".to_owned();
        store::update(&pool, &changed).await.unwrap();
        assert_eq!(
            store::load(&pool, "c-2").await.unwrap(),
            Some(changed.clone())
        );

        // A raw write of one column, with the same `updated_at` as before.
        sqlx::query("UPDATE tree_jobs SET project_id = 'other' WHERE id = 'c-2'")
            .execute(&pool)
            .await
            .unwrap();
        let loaded = store::load(&pool, "c-2").await.unwrap().unwrap();
        assert_eq!(loaded.project_id.as_deref(), Some("other"));

        // A raw write of the manifest alone, as the decision tools do, same `updated_at`.
        let mut manifest = changed.manifest.clone();
        manifest.goal = "rewritten".to_owned();
        sqlx::query("UPDATE tree_jobs SET manifest = ? WHERE id = 'c-2'")
            .bind(serde_json::to_string(&manifest).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        let loaded = store::load(&pool, "c-2").await.unwrap().unwrap();
        assert_eq!(loaded.manifest.goal, "rewritten");
    }

    #[tokio::test]
    async fn a_deleted_and_recreated_job_never_reuses_an_old_revision() {
        let pool = crate::testdb::fresh_pool().await;
        store::save(&pool, &job("c-3", "r-3", "first"))
            .await
            .unwrap();
        store::load(&pool, "c-3").await.unwrap();
        let before = rev_of(&pool, "c-3").await;

        sqlx::query("DELETE FROM tree_jobs WHERE id = 'c-3'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(store::load(&pool, "c-3").await.unwrap(), None);
        store::save(&pool, &job("c-3", "r-3", "second"))
            .await
            .unwrap();

        assert!(rev_of(&pool, "c-3").await > before);
        let loaded = store::load(&pool, "c-3").await.unwrap().unwrap();
        assert_eq!(loaded.goal, "second");
    }

    #[tokio::test]
    async fn two_databases_with_the_same_job_id_do_not_share_an_entry() {
        let first = crate::testdb::fresh_pool().await;
        let second = crate::testdb::fresh_pool().await;
        store::save(&first, &job("c-4", "r-4", "in the first"))
            .await
            .unwrap();
        store::save(&second, &job("c-4", "r-4", "in the second"))
            .await
            .unwrap();

        assert_eq!(
            store::load(&first, "c-4").await.unwrap().unwrap().goal,
            "in the first"
        );
        assert_eq!(
            store::load(&second, "c-4").await.unwrap().unwrap().goal,
            "in the second"
        );
        assert_eq!(
            store::load(&first, "c-4").await.unwrap().unwrap().goal,
            "in the first"
        );
    }

    #[tokio::test]
    async fn a_missing_job_loads_as_none() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(store::load(&pool, "nope").await.unwrap(), None);
    }
}
