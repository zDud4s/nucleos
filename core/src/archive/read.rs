//! Read side of the archive: one archived run or tree job with its dependent rows, as JSON.

use std::path::Path;

use serde_json::{Map, Value};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, Row, SqliteConnection};

use super::{Kind, RUNS, TREES};

/// The kind served at `/backups/archive/<name>/{id}`.
pub fn kind_named(name: &str) -> Option<&'static Kind> {
    [&RUNS, &TREES].into_iter().find(|k| k.name == name)
}

fn q(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The archived record `id` of `kind`: `{ <parent>: {..}, <dependent>: [..], .. }`.
/// `Ok(None)` when the archive file or the record does not exist.
pub async fn fetch(archive: &Path, kind: &Kind, id: &str) -> Result<Option<Value>, sqlx::Error> {
    if !archive.is_file() {
        return Ok(None);
    }
    let mut conn: SqliteConnection = SqliteConnectOptions::new()
        .filename(archive)
        .read_only(true)
        .disable_statement_logging()
        .connect()
        .await?;
    let result = fetch_on(&mut conn, kind, id).await;
    let _ = conn.close().await;
    result
}

async fn columns(conn: &mut SqliteConnection, table: &str) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query("SELECT name FROM pragma_table_info(?1)")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(|r| r.try_get(0)).collect()
}

/// All rows of `table` whose `link` column equals `id`, as a JSON array (blobs as hex).
async fn rows_of(
    conn: &mut SqliteConnection,
    table: &str,
    link: &str,
    id: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    let cols = columns(conn, table).await?;
    if cols.is_empty() {
        return Ok(Vec::new());
    }
    let pairs: Vec<String> = cols
        .iter()
        .filter(|c| c.as_str() != "src_rowid")
        .map(|c| {
            format!(
                "'{name}', CASE WHEN typeof({col}) = 'blob' THEN hex({col}) ELSE {col} END",
                name = c.replace('\'', "''"),
                col = q(c)
            )
        })
        .collect();
    let text = format!(
        "SELECT json_object({}) FROM {} WHERE CAST({} AS TEXT) = ?1 ORDER BY src_rowid",
        pairs.join(", "),
        q(table),
        q(link)
    );
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(text))
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
        .iter()
        .filter_map(|r| serde_json::from_str(r).ok())
        .collect())
}

pub(crate) async fn fetch_on(
    conn: &mut SqliteConnection,
    kind: &Kind,
    id: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let mut parent = rows_of(conn, kind.parent, kind.key, id).await?;
    let Some(first) = (!parent.is_empty()).then(|| parent.remove(0)) else {
        return Ok(None);
    };
    let mut out = Map::new();
    out.insert(kind.parent.to_owned(), first);
    for (table, link) in kind.dependents {
        out.insert(
            (*table).to_owned(),
            Value::Array(rows_of(conn, table, link, id).await?),
        );
    }
    Ok(Some(Value::Object(out)))
}
