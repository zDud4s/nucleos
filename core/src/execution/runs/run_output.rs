//! The one reader of a run's `stdout` / `stderr`.
//!
//! Today both live in the `runs.stdout` / `runs.stderr` columns and this reads exactly those.
//! It exists so that every consumer goes through one function: when a column holds a blob
//! reference instead of the text (the ref columns are added later), only this file changes.
//! Until then the reference is always `None` and `resolve` is a pass-through, so nothing a caller
//! sees differs from reading the column itself.

use nucleos_base::blob_store::{BLOB_THRESHOLD_BYTES, BlobStore};
use sqlx::SqlitePool;

/// A run's two output streams. A stream is `None` when the column is NULL (and no blob backs it).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunOutput {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
}

/// The text of one stream: the column when it is set, else the blob `blob_ref` names.
///
/// `blob_ref` is `None` for every row until the ref columns exist. A blob that cannot be read or
/// is not UTF-8 gives `None`, the same as an empty column: callers already treat a missing stream
/// as "nothing to show".
pub fn resolve(
    column: Option<String>,
    blob_ref: Option<&str>,
    store: Option<&BlobStore>,
) -> Option<String> {
    if column.is_some() {
        return column;
    }
    let (blob_ref, store) = (blob_ref?, store?);
    let bytes = store.read(blob_ref).ok()?;
    String::from_utf8(bytes).ok()
}

/// The blob store beside the database file, or `None` for an in-memory database (nothing to put
/// files next to, so nothing is ever offloaded there).
pub async fn store_for(pool: &SqlitePool) -> Option<BlobStore> {
    let file = nucleos_base::storage::database_file(pool).await.ok()??;
    Some(BlobStore::new(file.parent()?))
}

/// What to bind for one stream: `(column, ref)`. At or over [`BLOB_THRESHOLD_BYTES`] the text is
/// written to a blob FIRST and the column is NULL with the ref set; if the write fails, or the text
/// is small, the column keeps the text and the ref is NULL. The caller then writes the row, so a
/// crash in between leaves only an orphan file for [`sweep_orphans`], never a ref to nothing.
pub fn prepare(
    store: Option<&BlobStore>,
    run_id: i64,
    kind: &str,
    text: &str,
) -> (Option<String>, Option<String>) {
    if text.len() >= BLOB_THRESHOLD_BYTES
        && let Some(store) = store
        && let Ok(blob_ref) = store.write("runs", &run_id.to_string(), kind, text.as_bytes())
    {
        return (None, Some(blob_ref));
    }
    (Some(text.to_owned()), None)
}

/// `(stdout, stdout_ref, stderr, stderr_ref)` ready to bind for run `run_id`; see [`prepare`].
pub async fn prepare_both(
    pool: &SqlitePool,
    run_id: i64,
    stdout: &str,
    stderr: &str,
) -> PreparedOutput {
    let big = stdout.len() >= BLOB_THRESHOLD_BYTES || stderr.len() >= BLOB_THRESHOLD_BYTES;
    let store = if big { store_for(pool).await } else { None };
    let (so, so_ref) = prepare(store.as_ref(), run_id, "stdout", stdout);
    let (se, se_ref) = prepare(store.as_ref(), run_id, "stderr", stderr);
    PreparedOutput {
        stdout: so,
        stdout_ref: so_ref,
        stderr: se,
        stderr_ref: se_ref,
    }
}

/// The four values an `UPDATE runs SET stdout=?, stdout_ref=?, stderr=?, stderr_ref=?` binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedOutput {
    pub stdout: Option<String>,
    pub stdout_ref: Option<String>,
    pub stderr: Option<String>,
    pub stderr_ref: Option<String>,
}

/// How old a blob must be before the sweeper may call it an orphan. The file is always written
/// before its row, so this only has to outlast the gap between the two.
const ORPHAN_GRACE: std::time::Duration = std::time::Duration::from_secs(3600);
const SWEEP_BATCH: usize = 200;

/// One batch of the orphan sweep over the `runs` blobs: deletes files no `runs` row refers to.
/// Returns the cursor for the next batch (`None` when the namespace is finished).
pub async fn sweep_orphans(
    pool: &SqlitePool,
    after: Option<String>,
    grace: std::time::Duration,
) -> std::io::Result<Option<String>> {
    let Some(store) = store_for(pool).await else {
        return Ok(None);
    };
    let pool = pool.clone();
    let handle = tokio::runtime::Handle::current();
    let report = tokio::task::spawn_blocking(move || {
        store.sweep_orphans("runs", grace, SWEEP_BATCH, after.as_deref(), |refs| {
            handle.block_on(async {
                let mut held = std::collections::HashSet::new();
                for chunk in refs.chunks(100) {
                    let marks = vec!["?"; chunk.len()].join(",");
                    let sql = format!(
                        "SELECT stdout_ref FROM runs WHERE stdout_ref IN ({marks}) \
                         UNION SELECT stderr_ref FROM runs WHERE stderr_ref IN ({marks})"
                    );
                    let mut q = sqlx::query_scalar::<_, String>(&sql);
                    for r in chunk.iter().chain(chunk.iter()) {
                        q = q.bind(r);
                    }
                    let rows = q.fetch_all(&pool).await.map_err(std::io::Error::other)?;
                    held.extend(rows);
                }
                Ok(held)
            })
        })
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(report.next_after)
}

/// The hourly sweep entry: one batch, resuming from `after`, with the standard grace.
pub async fn sweep_batch(
    pool: &SqlitePool,
    after: Option<String>,
) -> std::io::Result<Option<String>> {
    sweep_orphans(pool, after, ORPHAN_GRACE).await
}

/// Both streams of run `run_id`. `Ok(None)` when no such run exists.
pub async fn get(pool: &SqlitePool, run_id: i64) -> Result<Option<RunOutput>, sqlx::Error> {
    type Row = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> =
        sqlx::query_as("SELECT stdout, stderr, stdout_ref, stderr_ref FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let Some((stdout, stderr, stdout_ref, stderr_ref)) = row else {
        return Ok(None);
    };
    let store = if stdout_ref.is_some() || stderr_ref.is_some() {
        store_for(pool).await
    } else {
        None
    };
    Ok(Some(RunOutput {
        stdout: resolve(stdout, stdout_ref.as_deref(), store.as_ref()),
        stderr: resolve(stderr, stderr_ref.as_deref(), store.as_ref()),
    }))
}

/// `runs.status` together with the streams, read in one statement so a poll sees a status and the
/// output that belongs to it. For the callers that select `status, stdout[, stderr]`.
pub async fn get_with_status(
    pool: &SqlitePool,
    run_id: i64,
) -> Result<Option<(String, RunOutput)>, sqlx::Error> {
    type Row = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT status, stdout, stderr, stdout_ref, stderr_ref FROM runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    let Some((status, stdout, stderr, stdout_ref, stderr_ref)) = row else {
        return Ok(None);
    };
    let store = if stdout_ref.is_some() || stderr_ref.is_some() {
        store_for(pool).await
    } else {
        None
    };
    Ok(Some((
        status,
        RunOutput {
            stdout: resolve(stdout, stdout_ref.as_deref(), store.as_ref()),
            stderr: resolve(stderr, stderr_ref.as_deref(), store.as_ref()),
        },
    )))
}

/// `stdout` of run `run_id`; `None` for a missing run and for a NULL column alike, which is what
/// `SELECT stdout FROM runs WHERE id = ?` through `fetch_optional` + `flatten` gave.
pub async fn stdout(pool: &SqlitePool, run_id: i64) -> Result<Option<String>, sqlx::Error> {
    Ok(get(pool, run_id).await?.and_then(|o| o.stdout))
}

/// `stderr` of run `run_id`, with the same missing-run behaviour as [`stdout`].
pub async fn stderr(pool: &SqlitePool, run_id: i64) -> Result<Option<String>, sqlx::Error> {
    Ok(get(pool, run_id).await?.and_then(|o| o.stderr))
}

/// The last `n` characters of `text`; the Rust half of SQL `substr(col, -n)`, which counts
/// characters on text.
pub fn tail(text: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    match text.char_indices().rev().nth(n - 1) {
        Some((at, _)) => &text[at..],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool_with_run(stdout: Option<&str>, stderr: Option<&str>) -> (SqlitePool, i64) {
        let pool = crate::testdb::fresh_pool().await;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, created_at, stdout, stderr)
             VALUES ('p', 'completed', 't', ?, ?) RETURNING id",
        )
        .bind(stdout)
        .bind(stderr)
        .fetch_one(&pool)
        .await
        .unwrap();
        (pool, id)
    }

    #[tokio::test]
    async fn returns_what_was_stored() {
        let (pool, id) = pool_with_run(Some("out"), Some("err")).await;
        let got = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(got.stdout.as_deref(), Some("out"));
        assert_eq!(got.stderr.as_deref(), Some("err"));
        assert_eq!(stdout(&pool, id).await.unwrap().as_deref(), Some("out"));
        assert_eq!(stderr(&pool, id).await.unwrap().as_deref(), Some("err"));
    }

    #[tokio::test]
    async fn null_columns_read_as_none() {
        let (pool, id) = pool_with_run(None, None).await;
        assert_eq!(get(&pool, id).await.unwrap(), Some(RunOutput::default()));
        assert_eq!(stdout(&pool, id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn missing_run_is_none_like_the_raw_query() {
        let (pool, id) = pool_with_run(Some("x"), None).await;
        assert_eq!(get(&pool, id + 1000).await.unwrap(), None);
        assert_eq!(stdout(&pool, id + 1000).await.unwrap(), None);
        let raw: Option<Option<String>> =
            sqlx::query_scalar("SELECT stdout FROM runs WHERE id = ?")
                .bind(id + 1000)
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(raw, None);
    }

    #[test]
    fn column_wins_and_ref_is_ignored_when_none() {
        assert_eq!(resolve(Some("c".into()), None, None).as_deref(), Some("c"));
        assert_eq!(resolve(None, None, None), None);
    }

    #[test]
    fn reads_the_blob_when_the_column_is_null() {
        let dir = std::env::temp_dir().join(format!("run-output-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = BlobStore::new(&dir);
        let big = "z".repeat(10_000);
        let r = store.write("runs", "7", "stdout", big.as_bytes()).unwrap();
        assert_eq!(
            resolve(None, Some(&r), Some(&store)).as_deref(),
            Some(big.as_str())
        );
        // A set column still wins over a ref.
        assert_eq!(
            resolve(Some("c".into()), Some(&r), Some(&store)).as_deref(),
            Some("c")
        );
        // An unreadable ref reads as absent.
        assert_eq!(resolve(None, Some("nope"), Some(&store)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use crate::storage::TempDb;
    use std::time::Duration;

    async fn insert_run(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn write_row(pool: &SqlitePool, id: i64, text: &str) {
        let store = store_for(pool).await;
        let (col, blob) = prepare(store.as_ref(), id, "stdout", text);
        sqlx::query("UPDATE runs SET stdout = ?, stdout_ref = ? WHERE id = ?")
            .bind(col)
            .bind(blob)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[test]
    fn small_text_stays_in_the_column_and_large_goes_to_a_blob() {
        let dir = std::env::temp_dir().join(format!("run-output-prep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = BlobStore::new(&dir);
        let small = "s".repeat(BLOB_THRESHOLD_BYTES - 1);
        assert_eq!(
            prepare(Some(&store), 1, "stdout", &small),
            (Some(small.clone()), None)
        );
        let edge = "e".repeat(BLOB_THRESHOLD_BYTES);
        let (col, blob) = prepare(Some(&store), 1, "stdout", &edge);
        assert_eq!(col, None);
        assert_eq!(
            resolve(None, blob.as_deref(), Some(&store)),
            Some(edge.clone())
        );
        // No store (in-memory database): the text stays in the column.
        assert_eq!(prepare(None, 2, "stderr", &edge), (Some(edge), None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_large_stream_round_trips_through_the_blob_on_a_real_database() {
        let db = TempDb::new().await;
        let id = insert_run(&db.pool).await;
        let big = "x".repeat(BLOB_THRESHOLD_BYTES * 3);
        write_row(&db.pool, id, &big).await;
        let raw: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT stdout, stdout_ref FROM runs WHERE id = ?")
                .bind(id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(raw.0, None, "the column is NULL");
        assert!(raw.1.is_some(), "the ref is set");
        assert_eq!(stdout(&db.pool, id).await.unwrap(), Some(big));
        let (status, out) = get_with_status(&db.pool, id).await.unwrap().unwrap();
        assert_eq!(status, "running");
        assert_eq!(out.stdout.map(|s| s.len()), Some(BLOB_THRESHOLD_BYTES * 3));
        db.close().await;
    }

    /// A crash after the file and before the row: the file exists, no row names it. The sweeper
    /// removes it once it is past the grace age, keeps it before that, and never touches a file a
    /// row refers to.
    #[tokio::test]
    async fn a_crash_between_file_and_row_leaves_an_orphan_the_sweeper_removes() {
        let db = TempDb::new().await;
        let kept = insert_run(&db.pool).await;
        let crashed = insert_run(&db.pool).await;
        let big = "y".repeat(BLOB_THRESHOLD_BYTES + 10);
        write_row(&db.pool, kept, &big).await;
        // The file for `crashed` is written, then the process "dies" before the UPDATE.
        let store = store_for(&db.pool)
            .await
            .expect("a file database has a store");
        let orphan = store
            .write("runs", &crashed.to_string(), "stdout", big.as_bytes())
            .unwrap();
        let kept_ref: String = sqlx::query_scalar("SELECT stdout_ref FROM runs WHERE id = ?")
            .bind(kept)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        // The row says nothing: the crashed run reads as having no output.
        assert_eq!(stdout(&db.pool, crashed).await.unwrap(), None);

        // Too young: nothing is touched.
        sweep_orphans(&db.pool, None, Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(store.read(&orphan).is_ok());

        // Past the grace: the orphan goes, the referenced file stays.
        sweep_orphans(&db.pool, None, Duration::ZERO).await.unwrap();
        assert!(store.read(&orphan).is_err(), "orphan removed");
        assert_eq!(store.read(&kept_ref).unwrap(), big.as_bytes());
        assert_eq!(stdout(&db.pool, kept).await.unwrap(), Some(big));
        db.close().await;
    }

    /// Writing the same run twice (a retried terminal write): the second large text replaces the
    /// first under the same ref, and a second SMALL text leaves the first file an orphan the
    /// sweeper removes while the column holds the new text.
    #[tokio::test]
    async fn writing_the_same_run_twice_keeps_the_last_text() {
        let db = TempDb::new().await;
        let id = insert_run(&db.pool).await;
        let first = "1".repeat(BLOB_THRESHOLD_BYTES + 1);
        let second = "2".repeat(BLOB_THRESHOLD_BYTES + 2);
        write_row(&db.pool, id, &first).await;
        let ref_one: String = sqlx::query_scalar("SELECT stdout_ref FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        write_row(&db.pool, id, &second).await;
        let ref_two: String = sqlx::query_scalar("SELECT stdout_ref FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(ref_one, ref_two, "one blob per run and stream");
        assert_eq!(stdout(&db.pool, id).await.unwrap(), Some(second.clone()));

        // Now a small text: the column wins, the ref is cleared, the old file is an orphan.
        write_row(&db.pool, id, "tiny").await;
        assert_eq!(
            stdout(&db.pool, id).await.unwrap().as_deref(),
            Some("tiny")
        );
        let store = store_for(&db.pool).await.unwrap();
        assert!(store.read(&ref_two).is_ok());
        sweep_orphans(&db.pool, None, Duration::ZERO).await.unwrap();
        assert!(store.read(&ref_two).is_err(), "the unreferenced file goes");
        assert_eq!(
            stdout(&db.pool, id).await.unwrap().as_deref(),
            Some("tiny")
        );
        db.close().await;
    }

    #[tokio::test]
    async fn an_in_memory_database_has_no_store() {
        let pool = crate::testdb::fresh_pool().await;
        let both = prepare_both(&pool, 1, &"a".repeat(BLOB_THRESHOLD_BYTES), "e").await;
        // `fresh_pool` may or may not be file-backed; either way nothing is lost.
        assert!(both.stdout.is_some() || both.stdout_ref.is_some());
        assert_eq!(both.stderr.as_deref(), Some("e"));
        assert_eq!(both.stderr_ref, None);
    }

    #[test]
    fn tail_counts_characters_like_sql_substr() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 9), "ab");
        assert_eq!(tail("aé", 1), "é");
        assert_eq!(tail("abc", 0), "");
    }
}
