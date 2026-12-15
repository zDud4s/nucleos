//! Which account a transcript belongs to: the transcript path is matched against the Claude config
//! dir of each account (`accounts.credential_locator`; NULL = the CLI's default dir).
//! Pure: no I/O, no database. Only directory paths are compared, never credentials.

use crate::accounts::Account;
use sqlx::SqlitePool;
use std::path::{Component, Path};

/// Path components, lower-cased on Windows (case-insensitive) and with `\` and `/` treated alike.
fn parts(path: &str) -> Vec<String> {
    Path::new(&path.replace('\\', "/"))
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| {
            let text = c.as_os_str().to_string_lossy().into_owned();
            if cfg!(windows) {
                text.to_lowercase()
            } else {
                text
            }
        })
        .collect()
}

fn is_under(path: &[String], dir: &[String]) -> bool {
    !dir.is_empty() && path.len() > dir.len() && path[..dir.len()] == dir[..]
}

/// The accounts plus the default config dir (the parent of the scanned `projects` root). A failed
/// read yields no accounts, so the column stays NULL and the ingest is never blocked.
pub async fn load(pool: &SqlitePool, projects_dir: &Path) -> (Vec<Account>, String) {
    let accounts = crate::accounts::store::list(pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "devtime: could not read the accounts");
            Vec::new()
        });
    let default_dir = projects_dir.parent().unwrap_or(projects_dir);
    (accounts, super::path_key(default_dir))
}

/// The id of the Claude account whose config dir holds `transcript`, or `None` when no account's
/// dir contains it. `default_dir` is the CLI's own config dir (`~/.claude`), which an account with
/// a NULL locator stands for. When dirs nest, the longest match wins.
pub fn resolve_account(
    transcript: &str,
    default_dir: &str,
    accounts: &[Account],
) -> Option<String> {
    let path = parts(transcript);
    let mut best: Option<(usize, &str)> = None;
    // The transcripts scanned here are the Claude adapter's, so only its accounts can own one.
    let engine = crate::accounts::adapters::claude::ENGINE;
    for account in accounts.iter().filter(|a| a.engine == engine) {
        let dir = match account.credential_locator.as_deref() {
            Some(locator) if !locator.trim().is_empty() => parts(locator),
            _ => parts(default_dir),
        };
        if is_under(&path, &dir) && best.is_none_or(|(len, _)| dir.len() > len) {
            best = Some((dir.len(), account.id.as_str()));
        }
    }
    best.map(|(_, id)| id.to_owned())
}

const BACKFILL_BATCH: i64 = 500;

/// One-shot: fills `devtime_files.account_id` for rows ingested before the column existed. Only
/// NULL rows are read and written (`AND account_id IS NULL` on the update), so a set value is never
/// overwritten and a rerun is a no-op; rows no account owns stay NULL. Never fails: errors are
/// logged and the backfill stops. Returns the number of rows updated.
pub async fn backfill(pool: &SqlitePool, projects_dir: &Path) -> u64 {
    let (accounts, default_dir) = load(pool, projects_dir).await;
    backfill_with(pool, &accounts, &default_dir).await
}

async fn backfill_with(pool: &SqlitePool, accounts: &[Account], default_dir: &str) -> u64 {
    if accounts.is_empty() {
        return 0;
    }
    let writer = crate::devtime::store::writer(pool);
    let mut updated = 0u64;
    let mut after = String::new();
    loop {
        // Keyset pagination on the primary key: unresolved rows stay NULL, so they must not be re-read.
        let rows: Vec<(String,)> = match sqlx::query_as(
            "SELECT path FROM devtime_files WHERE account_id IS NULL AND path > ? ORDER BY path LIMIT ?",
        )
        .bind(&after)
        .bind(BACKFILL_BATCH)
        .fetch_all(pool)
        .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "devtime: account backfill could not read the files");
                return updated;
            }
        };
        let Some((last,)) = rows.last() else {
            break;
        };
        after = last.clone();
        for (path,) in &rows {
            let Some(id) = resolve_account(path, default_dir, accounts) else {
                continue;
            };
            // Safe to retry: `account_id IS NULL` never overwrites a set value.
            match crate::storage::retry_write(|| {
                sqlx::query(
                    "UPDATE devtime_files SET account_id = ? WHERE path = ? AND account_id IS NULL",
                )
                .bind(&id)
                .bind(path)
                .execute(&writer)
            })
            .await
            {
                Ok(done) => updated += done.rows_affected(),
                Err(error) => {
                    tracing::warn!(%error, "devtime: account backfill could not update a file");
                    return updated;
                }
            }
        }
    }
    if updated > 0 {
        tracing::info!(
            updated,
            "devtime: backfilled the account of old transcripts"
        );
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{AccountId, AccountKind, AccountState};

    fn account(id: &str, locator: Option<&str>) -> Account {
        Account {
            id: AccountId(id.to_owned()),
            engine: crate::accounts::adapters::claude::ENGINE.into(),
            provider: "anthropic".into(),
            label: id.into(),
            kind: AccountKind::Subscription,
            credential_locator: locator.map(str::to_owned),
            state: AccountState::Active,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn pool() -> Vec<Account> {
        vec![
            account("default:claude", None),
            account("claude:ab12cd34", Some("/data/acc/work")),
        ]
    }

    #[tokio::test]
    async fn backfill_fills_only_resolvable_null_rows() {
        let db = crate::testdb::fresh_pool().await;
        let now = "2026-01-01T00:00:00Z";
        // `default:claude` is already seeded by the migrations; only the custom account is added.
        let mut a = account("claude:ab12cd34", Some("/data/acc/work"));
        a.created_at = now.into();
        a.updated_at = now.into();
        crate::accounts::store::insert(&db, &a).await.unwrap();
        for (path, acc) in [
            ("/home/u/.claude/projects/p/a.jsonl", None),
            ("/data/acc/work/projects/p/b.jsonl", None),
            ("/elsewhere/projects/p/c.jsonl", None),
            ("/data/acc/work/projects/p/d.jsonl", Some("default:claude")),
        ] {
            sqlx::query(
                "INSERT INTO devtime_files (path, parser_version, updated_at, account_id) VALUES (?, 1, ?, ?)",
            )
            .bind(path)
            .bind(now)
            .bind(acc)
            .execute(&db)
            .await
            .unwrap();
        }
        let accounts = crate::accounts::store::list(&db).await.unwrap();
        assert_eq!(backfill_with(&db, &accounts, "/home/u/.claude").await, 2);
        let got: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT path, account_id FROM devtime_files ORDER BY path")
                .fetch_all(&db)
                .await
                .unwrap();
        let of = |suffix: &str| {
            got.iter()
                .find(|(p, _)| p.ends_with(suffix))
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(of("a.jsonl").as_deref(), Some("default:claude"));
        assert_eq!(of("b.jsonl").as_deref(), Some("claude:ab12cd34"));
        assert_eq!(of("c.jsonl"), None);
        assert_eq!(of("d.jsonl").as_deref(), Some("default:claude"));
        // Idempotent.
        assert_eq!(backfill_with(&db, &accounts, "/home/u/.claude").await, 0);
    }

    #[test]
    fn default_dir_maps_to_the_default_account() {
        let got = resolve_account(
            "/home/u/.claude/projects/p/s.jsonl",
            "/home/u/.claude",
            &pool(),
        );
        assert_eq!(got.as_deref(), Some("default:claude"));
    }

    #[test]
    fn custom_dir_maps_to_its_account() {
        let got = resolve_account(
            "/data/acc/work/projects/p/s.jsonl",
            "/home/u/.claude",
            &pool(),
        );
        assert_eq!(got.as_deref(), Some("claude:ab12cd34"));
    }

    #[test]
    fn unknown_path_is_none() {
        let got = resolve_account("/elsewhere/projects/p/s.jsonl", "/home/u/.claude", &pool());
        assert_eq!(got, None);
        // A sibling dir sharing a name prefix is not inside the account dir.
        let got = resolve_account(
            "/data/acc/work2/projects/s.jsonl",
            "/home/u/.claude",
            &pool(),
        );
        assert_eq!(got, None);
    }
}
