//! The one reader of a run's `stdout` / `stderr`.
//!
//! Today both live in the `runs.stdout` / `runs.stderr` columns and this reads exactly those.
//! It exists so that every consumer goes through one function: when a column holds a blob
//! reference instead of the text (the ref columns are added later), only this file changes.
//! Until then the reference is always `None` and `resolve` is a pass-through, so nothing a caller
//! sees differs from reading the column itself.

use nucleos_base::blob_store::BlobStore;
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

/// Both streams of run `run_id`. `Ok(None)` when no such run exists.
pub async fn get(pool: &SqlitePool, run_id: i64) -> Result<Option<RunOutput>, sqlx::Error> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT stdout, stderr FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(stdout, stderr)| RunOutput {
        stdout: resolve(stdout, None, None),
        stderr: resolve(stderr, None, None),
    }))
}

/// `runs.status` together with the streams, read in one statement so a poll sees a status and the
/// output that belongs to it. For the callers that select `status, stdout[, stderr]`.
pub async fn get_with_status(
    pool: &SqlitePool,
    run_id: i64,
) -> Result<Option<(String, RunOutput)>, sqlx::Error> {
    type Row = (String, Option<String>, Option<String>);
    let row: Option<Row> = sqlx::query_as("SELECT status, stdout, stderr FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(status, stdout, stderr)| {
        (
            status,
            RunOutput {
                stdout: resolve(stdout, None, None),
                stderr: resolve(stderr, None, None),
            },
        )
    }))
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

    #[test]
    fn tail_counts_characters_like_sql_substr() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 9), "ab");
        assert_eq!(tail("aé", 1), "é");
        assert_eq!(tail("abc", 0), "");
    }
}
