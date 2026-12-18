//! Retention archive: finished runs and finished tree jobs older than a configurable age move,
//! in small batches, from `nucleos.db` into a sibling SQLite file (`nucleos-archive.db`).
//! Design and operations are in `docs/db-archive.md`; the read side is [`read`].
//!
//! Safety rules, in the order a batch applies them:
//! 1. **Eligible**: the parent row is terminal and older than the cutoff, and nothing outside the
//!    movable tables points at it. Pointers are found from the live schema (declared foreign keys
//!    plus columns named like the parent's id), so a table added later blocks by default.
//! 2. **Copy**: the parent and its dependents are copied into the archive (`INSERT OR IGNORE` on
//!    the source rowid, so a repeat copies nothing new) and that transaction commits first.
//! 3. **Verify + delete** in one `BEGIN IMMEDIATE` on the main file: blockers are re-checked, every
//!    source row must have an identical archive row, only then are the dependents and the parent
//!    deleted. Any mismatch rolls back and leaves the rows in place for the next pass.
//!
//! A crash between 2 and 3 leaves a copy and the original: the next pass copies nothing new and
//! deletes. Nothing is ever deleted without a verified archive copy.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sqlx::{Row, SqliteConnection, SqlitePool};

pub mod read;

/// The archive file, next to the main database.
pub const ARCHIVE_FILE: &str = "nucleos-archive.db";
/// Environment variable holding the age in days; `0` switches the archive off.
pub const AFTER_DAYS_ENV: &str = "NUCLEOS_ARCHIVE_AFTER_DAYS";
/// Default age before a finished run or tree job is archived.
pub const DEFAULT_AFTER_DAYS: i64 = 60;

const ARCH: &str = "arch";

/// One kind of archived record: a parent table and the dependent tables that travel with it.
pub struct Kind {
    pub name: &'static str,
    pub parent: &'static str,
    /// The parent's id column.
    pub key: &'static str,
    /// Whether ids are integers (else text).
    pub int_ids: bool,
    /// (table, column pointing at the parent id) of the rows that move with the parent.
    pub dependents: &'static [(&'static str, &'static str)],
    /// Whether a column of another table, by name, points at the parent.
    links: fn(&str) -> bool,
    /// Tables the generic blocker scan leaves out (their rule is in `eligible`).
    skip_tables: &'static [&'static str],
    /// The cheap filter on `p`, with `?1` = the cutoff text.
    eligible: &'static str,
}

fn run_links(column: &str) -> bool {
    column == "run_id" || column.ends_with("_run_id") || column == "lineage_root_id"
}

fn tree_links(column: &str) -> bool {
    column == "tree_job_id" || column == "tree_id"
}

/// Terminal runs: the statuses of `execution::runs::TERMINAL_RUN_STATUSES`, spelled out so the
/// filter is one literal (a test keeps the two together).
pub const RUNS: Kind = Kind {
    name: "runs",
    parent: "runs",
    key: "id",
    int_ids: true,
    dependents: &[
        ("run_events", "run_id"),
        ("run_untrusted_reads", "run_id"),
        ("run_message_origins", "run_id"),
        ("run_loadout", "run_id"),
        ("run_knowledge", "run_id"),
    ],
    links: run_links,
    skip_tables: &[],
    eligible: "p.status IN ('completed','failed','cancelled','interrupted','timed_out','superseded') \
               AND (p.completed_at < ?1 OR (p.completed_at IS NULL AND p.created_at < ?1))",
};

/// Finished tree jobs without an open decision. Nodes (`work_nodes.tree_job_id`) block, so a tree
/// moves only once nothing else names it.
pub const TREES: Kind = Kind {
    name: "trees",
    parent: "tree_jobs",
    key: "id",
    int_ids: false,
    dependents: &[("tree_journal", "tree_job_id")],
    links: tree_links,
    skip_tables: &["decisions"],
    eligible: "p.state = 'finished' AND p.updated_at < ?1 \
               AND NOT EXISTS (SELECT 1 FROM main.decisions d WHERE d.tree_id = p.id AND d.status = 'open')",
};

/// How a pass runs.
#[derive(Debug, Clone)]
pub struct Settings {
    pub after_days: i64,
    pub batch_rows: i64,
    pub max_batches: u32,
    /// Pause between batches, so the write path is free in between.
    pub pause: Duration,
}

impl Settings {
    /// `None` when switched off (`NUCLEOS_ARCHIVE_AFTER_DAYS=0`).
    pub fn from_env() -> Option<Self> {
        let days = std::env::var(AFTER_DAYS_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_AFTER_DAYS);
        (days > 0).then(|| Self::with_days(days))
    }

    pub fn with_days(after_days: i64) -> Self {
        Self {
            after_days,
            batch_rows: 100,
            max_batches: 100,
            pause: Duration::from_millis(250),
        }
    }
}

/// What one pass moved.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub runs: usize,
    pub trees: usize,
    /// Dependent rows moved along with the parents.
    pub dependent_rows: usize,
    /// The pass stopped early because the write path was busy.
    pub backed_off: bool,
}

/// The archive file for a main database file (`None` for an in-memory or missing database).
pub fn archive_path_for(db_file: &Path) -> Option<PathBuf> {
    let parent = db_file.parent()?;
    db_file.is_file().then(|| parent.join(ARCHIVE_FILE))
}

/// One scheduled pass on the daemon's database: gated on an idle shared pool and the maintenance
/// lock for every batch, on a connection of its own.
pub async fn run_pass(shared: &SqlitePool) -> Result<Report, sqlx::Error> {
    let Some(settings) = Settings::from_env() else {
        return Ok(Report::default());
    };
    let db_file = shared.connect_options().get_filename().to_owned();
    let Some(archive) = archive_path_for(&db_file) else {
        return Ok(Report::default());
    };
    let background = nucleos_base::storage::open_background(&db_file).await?;
    let result = async {
        let mut conn = background.acquire().await?;
        pass_on(&mut conn, &archive, &settings, || {
            nucleos_base::maintenance::global().try_acquire_when_idle(shared)
        })
        .await
    }
    .await;
    background.close().await;
    result
}

/// A pass on `conn`. `gate` is asked before every batch; `None` backs the pass off, `Some(guard)`
/// is held for the batch.
pub async fn pass_on<G>(
    conn: &mut SqliteConnection,
    archive: &Path,
    settings: &Settings,
    mut gate: impl FnMut() -> Option<G>,
) -> Result<Report, sqlx::Error> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(settings.after_days))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    sqlx::query("ATTACH DATABASE ?1 AS arch")
        .bind(archive.to_string_lossy().into_owned())
        .execute(&mut *conn)
        .await?;
    let result = pass_attached(conn, settings, &cutoff, &mut gate).await;
    let _ = sqlx::query("DETACH DATABASE arch")
        .execute(&mut *conn)
        .await;
    result
}

async fn pass_attached<G>(
    conn: &mut SqliteConnection,
    settings: &Settings,
    cutoff: &str,
    gate: &mut impl FnMut() -> Option<G>,
) -> Result<Report, sqlx::Error> {
    let _ = sqlx::query("PRAGMA arch.journal_mode = WAL")
        .fetch_optional(&mut *conn)
        .await;
    let mut report = Report::default();
    for kind in [&TREES, &RUNS] {
        ensure_archive_tables(conn, kind).await?;
        let blockers = link_columns(conn, kind).await?;
        let mut cursor = 0_i64;
        for _ in 0..settings.max_batches {
            let Some(guard) = gate() else {
                report.backed_off = true;
                return Ok(report);
            };
            let (ids, last) = candidates(conn, kind, cutoff, cursor, settings.batch_rows).await?;
            if ids.is_empty() {
                break;
            }
            cursor = last;
            let (parents, rows) = move_batch(conn, kind, &blockers, &ids).await?;
            if kind.name == "runs" {
                report.runs += parents;
            } else {
                report.trees += parents;
            }
            report.dependent_rows += rows;
            drop(guard);
            if !settings.pause.is_zero() {
                tokio::time::sleep(settings.pause).await;
            }
        }
    }
    Ok(report)
}

fn q(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sql(text: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(text)
}

/// Eligible-by-age parents after `cursor` (a rowid), lowest rowid first, and the last rowid seen.
async fn candidates(
    conn: &mut SqliteConnection,
    kind: &Kind,
    cutoff: &str,
    cursor: i64,
    limit: i64,
) -> Result<(Vec<Value>, i64), sqlx::Error> {
    let text = format!(
        "SELECT p.rowid, CAST(p.{key} AS TEXT) FROM main.{parent} p \
         WHERE p.rowid > ?2 AND {eligible} ORDER BY p.rowid LIMIT ?3",
        key = q(kind.key),
        parent = q(kind.parent),
        eligible = kind.eligible,
    );
    let rows = sqlx::query(sql(text))
        .bind(cutoff)
        .bind(cursor)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
    let mut last = cursor;
    let mut ids = Vec::new();
    for row in rows {
        last = row.try_get::<i64, _>(0)?;
        let id: String = row.try_get(1)?;
        ids.push(match (kind.int_ids, id.parse::<i64>()) {
            (true, Ok(n)) => Value::from(n),
            _ => Value::from(id),
        });
    }
    Ok((ids, last))
}

async fn table_columns(
    conn: &mut SqliteConnection,
    table: &str,
    schema: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows = sqlx::query("SELECT name, type FROM pragma_table_info(?1, ?2)")
        .bind(table)
        .bind(schema)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// Every (table, column) outside the movable tables that can point at a parent of `kind`.
async fn link_columns(
    conn: &mut SqliteConnection,
    kind: &Kind,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
         AND sql NOT LIKE 'CREATE VIRTUAL%'",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut found = Vec::new();
    for table in tables {
        let movable = kind.dependents.iter().any(|(t, _)| *t == table);
        if movable || kind.skip_tables.contains(&table.as_str()) {
            continue;
        }
        let declared: Vec<String> = sqlx::query_scalar(
            "SELECT \"from\" FROM pragma_foreign_key_list(?1, 'main') WHERE lower(\"table\") = lower(?2)",
        )
        .bind(&table)
        .bind(kind.parent)
        .fetch_all(&mut *conn)
        .await?;
        for (column, _) in table_columns(conn, &table, "main").await? {
            if (kind.links)(&column) || declared.contains(&column) {
                found.push((table.clone(), column));
            }
        }
    }
    Ok(found)
}

fn id_text(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}

/// The ids among `ids` that some blocker column still points at.
async fn blocked(
    conn: &mut SqliteConnection,
    kind: &Kind,
    blockers: &[(String, String)],
    ids: &[Value],
) -> Result<HashSet<String>, sqlx::Error> {
    let json = Value::Array(ids.to_vec()).to_string();
    let mut set = HashSet::new();
    for (table, column) in blockers {
        // A row naming itself (the parent table) does not block.
        let own = if table == kind.parent {
            format!(" AND rowid IS NOT {}", q(column))
        } else {
            String::new()
        };
        let text = format!(
            "SELECT DISTINCT CAST({c} AS TEXT) FROM main.{t} \
             WHERE ({c} IN (SELECT value FROM json_each(?1)) \
             OR {c} IN (SELECT CAST(value AS TEXT) FROM json_each(?1))){own}",
            c = q(column),
            t = q(table),
        );
        let hit: Vec<Option<String>> = sqlx::query_scalar(sql(text))
            .bind(&json)
            .fetch_all(&mut *conn)
            .await?;
        set.extend(hit.into_iter().flatten());
    }
    Ok(set)
}

/// Creates (or widens) the archive twin of each table of `kind`. A twin has the source's columns
/// without constraints, plus `src_rowid`, unique, which makes a repeat copy a no-op.
pub(crate) async fn ensure_archive_tables(
    conn: &mut SqliteConnection,
    kind: &Kind,
) -> Result<(), sqlx::Error> {
    let mut tables = vec![(kind.parent, kind.key)];
    tables.extend(kind.dependents.iter().copied());
    for (table, link) in tables {
        let source = table_columns(conn, table, "main").await?;
        let have: Vec<String> = table_columns(conn, table, ARCH)
            .await?
            .into_iter()
            .map(|c| c.0)
            .collect();
        if have.is_empty() {
            let defs: Vec<String> = source
                .iter()
                .map(|(n, t)| format!("{} {}", q(n), t))
                .collect();
            let t = q(table);
            let statements = [
                format!(
                    "CREATE TABLE arch.{t} (src_rowid INTEGER NOT NULL, {})",
                    defs.join(", ")
                ),
                format!(
                    "CREATE UNIQUE INDEX arch.{} ON {t} (src_rowid)",
                    q(&format!("{table}_src"))
                ),
                format!(
                    "CREATE INDEX arch.{} ON {t} ({})",
                    q(&format!("{table}_link")),
                    q(link)
                ),
            ];
            for statement in statements {
                sqlx::query(sql(statement)).execute(&mut *conn).await?;
            }
        } else {
            for (name, ty) in source.iter().filter(|(n, _)| !have.contains(n)) {
                sqlx::query(sql(format!(
                    "ALTER TABLE arch.{} ADD COLUMN {} {ty}",
                    q(table),
                    q(name)
                )))
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    Ok(())
}

/// The column of `table` holding the parent id.
fn link_column(kind: &Kind, table: &str) -> &'static str {
    kind.dependents
        .iter()
        .find(|(t, _)| *t == table)
        .map_or(kind.key, |(_, c)| *c)
}

/// `WHERE` of a table's rows for the ids in `?1` (a JSON array), on columns of `alias`.
fn selector(kind: &Kind, table: &str, alias: &str) -> String {
    format!(
        "{alias}{} IN (SELECT value FROM json_each(?1))",
        q(link_column(kind, table))
    )
}

fn all_tables(kind: &Kind) -> Vec<&'static str> {
    let mut tables: Vec<&'static str> = kind.dependents.iter().map(|d| d.0).collect();
    tables.push(kind.parent);
    tables
}

/// Copy, verify, delete one batch. Returns (parents moved, dependent rows moved).
async fn move_batch(
    conn: &mut SqliteConnection,
    kind: &Kind,
    blockers: &[(String, String)],
    ids: &[Value],
) -> Result<(usize, usize), sqlx::Error> {
    let first = blocked(conn, kind, blockers, ids).await?;
    let live: Vec<Value> = ids
        .iter()
        .filter(|v| !first.contains(&id_text(v)))
        .cloned()
        .collect();
    if live.is_empty() {
        return Ok((0, 0));
    }
    let json = Value::Array(live.clone()).to_string();
    let tables = all_tables(kind);

    // Copy, committed on its own before anything is deleted.
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let copied = copy_rows(conn, kind, &tables, &json).await;
    end_transaction(conn, copied.is_ok()).await?;
    copied?;

    // Re-check, verify and delete under the main write lock.
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let outcome = verify_and_delete(conn, kind, blockers, &live, &tables).await;
    end_transaction(conn, outcome.is_ok()).await?;
    outcome
}

async fn end_transaction(conn: &mut SqliteConnection, commit: bool) -> Result<(), sqlx::Error> {
    let verb = if commit { "COMMIT" } else { "ROLLBACK" };
    sqlx::query(verb).execute(&mut *conn).await?;
    Ok(())
}

async fn copy_rows(
    conn: &mut SqliteConnection,
    kind: &Kind,
    tables: &[&str],
    json: &str,
) -> Result<(), sqlx::Error> {
    for table in tables {
        let list: Vec<String> = table_columns(conn, table, "main")
            .await?
            .iter()
            .map(|c| q(&c.0))
            .collect();
        let list = list.join(", ");
        sqlx::query(sql(format!(
            "INSERT OR IGNORE INTO arch.{t} (src_rowid, {list}) \
             SELECT rowid, {list} FROM main.{t} WHERE {w}",
            t = q(table),
            w = selector(kind, table, "")
        )))
        .bind(json)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn verify_and_delete(
    conn: &mut SqliteConnection,
    kind: &Kind,
    blockers: &[(String, String)],
    live: &[Value],
    tables: &[&str],
) -> Result<(usize, usize), sqlx::Error> {
    let late = blocked(conn, kind, blockers, live).await?;
    let ids: Vec<Value> = live
        .iter()
        .filter(|v| !late.contains(&id_text(v)))
        .cloned()
        .collect();
    if ids.is_empty() {
        return Ok((0, 0));
    }
    let json = Value::Array(ids.clone()).to_string();
    for table in tables {
        let same: Vec<String> = table_columns(conn, table, "main")
            .await?
            .iter()
            .map(|(c, _)| format!("a.{c} IS m.{c}", c = q(c)))
            .collect();
        let t = q(table);
        let total: i64 = sqlx::query_scalar(sql(format!(
            "SELECT count(*) FROM main.{t} WHERE {}",
            selector(kind, table, "")
        )))
        .bind(&json)
        .fetch_one(&mut *conn)
        .await?;
        let matching: i64 = sqlx::query_scalar(sql(format!(
            "SELECT count(*) FROM main.{t} m JOIN arch.{t} a ON a.src_rowid = m.rowid \
             WHERE {} AND {}",
            selector(kind, table, "m."),
            same.join(" AND ")
        )))
        .bind(&json)
        .fetch_one(&mut *conn)
        .await?;
        if total != matching {
            return Err(sqlx::Error::Protocol(format!(
                "archive verify failed for {table}: {matching} of {total} rows match"
            )));
        }
    }
    let mut dependents = 0;
    for table in tables {
        let done = sqlx::query(sql(format!(
            "DELETE FROM main.{} WHERE {}",
            q(table),
            selector(kind, table, "")
        )))
        .bind(&json)
        .execute(&mut *conn)
        .await?
        .rows_affected() as usize;
        if *table != kind.parent {
            dependents += done;
        }
    }
    Ok((ids.len(), dependents))
}

#[cfg(test)]
mod tests;
