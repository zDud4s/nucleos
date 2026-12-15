//! The write-site ledger in `nucleos.db`: rows, filters and the queries over them.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::resources::kinds::{
    Creator, OwnerKind, ReleaseWhy, Retention, SiteKind, SiteSpec, SiteState,
};

/// Audit rows older than this are pruned.
const ACTION_RETENTION_SECS: i64 = 365 * 24 * 60 * 60;

/// One `write_sites` row. Times are Unix seconds.
#[derive(Clone, PartialEq, Debug, serde::Serialize)]
pub struct SiteRow {
    pub id: i64,
    pub kind: SiteKind,
    pub path: String,
    pub volume: String,
    pub project_id: Option<String>,
    pub owner_kind: String,
    pub owner_id: Option<String>,
    pub created_at: i64,
    pub created_by: String,
    pub state: SiteState,
    pub last_used_at: Option<i64>,
    pub bytes_last: Option<i64>,
    pub bytes_peak: Option<i64>,
    pub sized_at: Option<i64>,
    pub cap_bytes: Option<i64>,
    pub retention: Retention,
    pub reclaim_at: Option<i64>,
    pub pinned: bool,
    pub held_reason: Option<String>,
}

/// Which rows a listing returns; `None` matches everything.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct SiteFilter {
    pub kind: Option<SiteKind>,
    pub project: Option<String>,
    pub state: Option<SiteState>,
}

/// One `resource_actions` audit row (the id is assigned by the database).
#[derive(Clone, Default, PartialEq, Debug, serde::Serialize)]
pub struct ActionRow {
    pub at: i64,
    pub resource: String,
    pub rung: Option<i64>,
    pub action: String,
    pub target: Option<String>,
    pub project_id: Option<String>,
    pub permission: Option<String>,
    pub outcome: Option<String>,
    pub reason: Option<String>,
    pub before_json: Option<String>,
    pub after_json: Option<String>,
    pub decision_id: Option<String>,
}

/// The canonical ledger form of a path: `/` separators, no trailing slash, case kept.
/// A volume root keeps its slash (`C:/`, `/`).
pub fn normalize_path(path: &str) -> String {
    let slashed = path.replace('\\', "/");
    let trimmed = slashed.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.ends_with(':') {
        format!("{trimmed}/")
    } else {
        trimmed.to_string()
    }
}

/// The volume root of a normalised path: `C:/` for a drive path, `/` for an absolute Unix path,
/// `//server/share/` for a UNC path, and empty when the path is relative.
fn volume_of(normalized: &str) -> String {
    if let Some(rest) = normalized.strip_prefix("//") {
        let mut parts = rest.splitn(3, '/');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        return format!("//{server}/{share}/");
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return format!("{}/", &normalized[..2]);
    }
    if normalized.starts_with('/') {
        return "/".to_string();
    }
    String::new()
}

pub(crate) fn state_str(state: SiteState) -> &'static str {
    match state {
        SiteState::Live => "live",
        SiteState::Idle => "idle",
        SiteState::Orphan => "orphan",
        SiteState::Reclaiming => "reclaiming",
        SiteState::Gone => "gone",
    }
}

pub(crate) fn parse_state(s: &str) -> Option<SiteState> {
    Some(match s {
        "live" => SiteState::Live,
        "idle" => SiteState::Idle,
        "orphan" => SiteState::Orphan,
        "reclaiming" => SiteState::Reclaiming,
        "gone" => SiteState::Gone,
        _ => return None,
    })
}

pub(crate) fn owner_kind_str(kind: OwnerKind) -> &'static str {
    match kind {
        OwnerKind::Run => "run",
        OwnerKind::Job => "job",
        OwnerKind::Item => "item",
        OwnerKind::Tree => "tree",
        OwnerKind::Branch => "branch",
        OwnerKind::Leaf => "leaf",
        OwnerKind::Project => "project",
        OwnerKind::System => "system",
        OwnerKind::ToolShared => "tool_shared",
    }
}

pub(crate) fn creator_str(creator: &Creator) -> String {
    match creator {
        Creator::Nucleos => "nucleos".to_string(),
        Creator::Tool(name) => format!("tool:{name}"),
        Creator::Unknown => "unknown".to_string(),
    }
}

fn decode_err(column: &str, value: &str) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: format!("unexpected value {value:?}").into(),
    }
}

fn site_from_row(row: &SqliteRow) -> sqlx::Result<SiteRow> {
    let kind: String = row.try_get("kind")?;
    let state: String = row.try_get("state")?;
    let retention: String = row.try_get("retention")?;
    Ok(SiteRow {
        id: row.try_get("id")?,
        kind: SiteKind::parse(&kind).ok_or_else(|| decode_err("kind", &kind))?,
        path: row.try_get("path")?,
        volume: row.try_get("volume")?,
        project_id: row.try_get("project_id")?,
        owner_kind: row.try_get("owner_kind")?,
        owner_id: row.try_get("owner_id")?,
        created_at: row.try_get("created_at")?,
        created_by: row.try_get("created_by")?,
        state: parse_state(&state).ok_or_else(|| decode_err("state", &state))?,
        last_used_at: row.try_get("last_used_at")?,
        bytes_last: row.try_get("bytes_last")?,
        bytes_peak: row.try_get("bytes_peak")?,
        sized_at: row.try_get("sized_at")?,
        cap_bytes: row.try_get("cap_bytes")?,
        retention: serde_json::from_str(&retention)
            .map_err(|_| decode_err("retention", &retention))?,
        reclaim_at: row.try_get("reclaim_at")?,
        pinned: row.try_get::<i64, _>("pinned")? != 0,
        held_reason: row.try_get("held_reason")?,
    })
}

/// Registers a site and returns its id. Idempotent by normalised path: a second registration
/// returns the existing row untouched, except that a `gone` row comes back to `live` (the
/// directory was created again).
pub async fn register(pool: &SqlitePool, spec: &SiteSpec, now: i64) -> sqlx::Result<i64> {
    let path = normalize_path(&spec.path.to_string_lossy());
    let volume = volume_of(&path);
    let retention =
        serde_json::to_string(&spec.retention).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let cap = spec.cap_bytes.map(|b| i64::try_from(b).unwrap_or(i64::MAX));
    sqlx::query(
        "INSERT INTO write_sites (kind, path, volume, project_id, owner_kind, owner_id, \
         created_at, created_by, state, last_used_at, cap_bytes, retention) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'live', ?7, ?9, ?10) \
         ON CONFLICT(path) DO UPDATE SET state = 'live', last_used_at = excluded.created_at \
         WHERE write_sites.state = 'gone'",
    )
    .bind(spec.kind.as_str())
    .bind(&path)
    .bind(&volume)
    .bind(&spec.project_id)
    .bind(owner_kind_str(spec.owner.kind))
    .bind(&spec.owner.id)
    .bind(now)
    .bind(creator_str(&spec.created_by))
    .bind(cap)
    .bind(&retention)
    .execute(pool)
    .await?;
    sqlx::query_scalar("SELECT id FROM write_sites WHERE path = ?1")
        .bind(&path)
        .fetch_one(pool)
        .await
}

/// Records a use of the site.
pub async fn touch(pool: &SqlitePool, id: i64, now: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE write_sites SET last_used_at = ?2 WHERE id = ?1")
        .bind(id)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

/// The owner let go of the site: an ended owner leaves it `idle`, an abandoned one `orphan`.
/// The release instant is the last known use. Sites already reclaiming or gone are left alone.
pub async fn release(pool: &SqlitePool, id: i64, why: ReleaseWhy, now: i64) -> sqlx::Result<()> {
    let state = match why {
        ReleaseWhy::OwnerEnded => SiteState::Idle,
        ReleaseWhy::Abandoned => SiteState::Orphan,
    };
    sqlx::query(
        "UPDATE write_sites SET state = ?2, last_used_at = ?3 \
         WHERE id = ?1 AND state NOT IN ('reclaiming', 'gone')",
    )
    .bind(id)
    .bind(state_str(state))
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stores a measured size; `bytes_peak` keeps the largest size ever seen.
pub async fn set_size(pool: &SqlitePool, id: i64, bytes: i64, now: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE write_sites SET bytes_last = ?2, \
         bytes_peak = MAX(COALESCE(bytes_peak, ?2), ?2), sized_at = ?3 WHERE id = ?1",
    )
    .bind(id)
    .bind(bytes)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_state(pool: &SqlitePool, id: i64, state: SiteState) -> sqlx::Result<()> {
    sqlx::query("UPDATE write_sites SET state = ?2 WHERE id = ?1")
        .bind(id)
        .bind(state_str(state))
        .execute(pool)
        .await?;
    Ok(())
}

/// Marks why a site is kept past its retention (`None` clears the hold).
pub async fn set_held(pool: &SqlitePool, id: i64, reason: Option<&str>) -> sqlx::Result<()> {
    sqlx::query("UPDATE write_sites SET held_reason = ?2 WHERE id = ?1")
        .bind(id)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_reclaim_at(pool: &SqlitePool, id: i64, at: Option<i64>) -> sqlx::Result<()> {
    sqlx::query("UPDATE write_sites SET reclaim_at = ?2 WHERE id = ?1")
        .bind(id)
        .bind(at)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<SiteRow>> {
    sqlx::query("SELECT * FROM write_sites WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(site_from_row)
        .transpose()
}

/// Looks a site up by path; the path is normalised first.
pub async fn get_by_path(pool: &SqlitePool, path: &str) -> sqlx::Result<Option<SiteRow>> {
    sqlx::query("SELECT * FROM write_sites WHERE path = ?1")
        .bind(normalize_path(path))
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(site_from_row)
        .transpose()
}

/// Rows matching every set field of the filter, oldest id first, at most `limit`.
pub async fn list(
    pool: &SqlitePool,
    filter: &SiteFilter,
    limit: i64,
) -> sqlx::Result<Vec<SiteRow>> {
    sqlx::query(
        "SELECT * FROM write_sites \
         WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR project_id = ?2) \
         AND (?3 IS NULL OR state = ?3) ORDER BY id LIMIT ?4",
    )
    .bind(filter.kind.map(|k| k.as_str()))
    .bind(&filter.project)
    .bind(filter.state.map(state_str))
    .bind(limit)
    .fetch_all(pool)
    .await?
    .iter()
    .map(site_from_row)
    .collect()
}

pub async fn record_action(pool: &SqlitePool, a: &ActionRow) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO resource_actions (at, resource, rung, action, target, project_id, \
         permission, outcome, reason, before_json, after_json, decision_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )
    .bind(a.at)
    .bind(&a.resource)
    .bind(a.rung)
    .bind(&a.action)
    .bind(&a.target)
    .bind(&a.project_id)
    .bind(&a.permission)
    .bind(&a.outcome)
    .bind(&a.reason)
    .bind(&a.before_json)
    .bind(&a.after_json)
    .bind(&a.decision_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Drops audit rows older than 365 days; returns how many.
pub async fn prune_actions(pool: &SqlitePool, now: i64) -> sqlx::Result<u64> {
    let done = sqlx::query("DELETE FROM resource_actions WHERE at < ?1")
        .bind(now - ACTION_RETENTION_SECS)
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::time::Duration;

    use crate::resources::kinds::{Owner, Since};

    const DAY: i64 = 24 * 60 * 60;

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn spec(kind: SiteKind, path: &str, project: Option<&str>) -> SiteSpec {
        SiteSpec {
            kind,
            path: PathBuf::from(path),
            project_id: project.map(str::to_string),
            owner: Owner {
                kind: OwnerKind::Run,
                id: Some("run-1".to_string()),
            },
            created_by: Creator::Nucleos,
            cap_bytes: kind.default_cap_bytes(),
            retention: kind.default_retention(),
        }
    }

    #[test]
    fn normalize_path_uses_forward_slashes_and_drops_the_trailing_one() {
        assert_eq!(normalize_path(r"C:\Dev\Target\"), "C:/Dev/Target");
        assert_eq!(normalize_path("/home/x/"), "/home/x");
        assert_eq!(normalize_path(r"C:\"), "C:/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(volume_of("C:/Dev/Target"), "C:/");
        assert_eq!(volume_of("/home/x"), "/");
        assert_eq!(volume_of("//srv/share/dir"), "//srv/share/");
    }

    #[tokio::test]
    async fn register_is_idempotent_by_path() {
        let pool = test_pool().await;
        let a = spec(SiteKind::Scratch, r"C:\dev\scratch\a", None);
        let b = spec(SiteKind::Scratch, "C:/dev/scratch/a/", None);
        let first = register(&pool, &a, 100).await.unwrap();
        let second = register(&pool, &b, 200).await.unwrap();
        assert_eq!(first, second);
        let all = list(&pool, &SiteFilter::default(), 10).await.unwrap();
        assert_eq!(all.len(), 1);
        let row = &all[0];
        assert_eq!(row.path, "C:/dev/scratch/a");
        assert_eq!(row.volume, "C:/");
        assert_eq!(row.created_at, 100);
        assert_eq!(row.state, SiteState::Live);
        assert_eq!(row.owner_kind, "run");
        assert_eq!(row.owner_id.as_deref(), Some("run-1"));
        assert_eq!(row.created_by, "nucleos");
        assert_eq!(row.retention, SiteKind::Scratch.default_retention());
        assert!(!row.pinned);
        let by_path = get_by_path(&pool, r"C:\dev\scratch\a").await.unwrap();
        assert_eq!(by_path.map(|r| r.id), Some(first));
    }

    #[tokio::test]
    async fn release_moves_live_to_idle_or_orphan() {
        let pool = test_pool().await;
        let ended = register(&pool, &spec(SiteKind::WorktreeRun, "/w/run-1", None), 1)
            .await
            .unwrap();
        let dropped = register(&pool, &spec(SiteKind::WorktreeRun, "/w/run-2", None), 1)
            .await
            .unwrap();
        release(&pool, ended, ReleaseWhy::OwnerEnded, 50)
            .await
            .unwrap();
        release(&pool, dropped, ReleaseWhy::Abandoned, 60)
            .await
            .unwrap();
        let ended_row = get(&pool, ended).await.unwrap().unwrap();
        assert_eq!(ended_row.state, SiteState::Idle);
        assert_eq!(ended_row.last_used_at, Some(50));
        assert_eq!(
            get(&pool, dropped).await.unwrap().unwrap().state,
            SiteState::Orphan
        );

        // A site already being reclaimed is not pulled back by a late release.
        set_state(&pool, ended, SiteState::Reclaiming)
            .await
            .unwrap();
        release(&pool, ended, ReleaseWhy::Abandoned, 70)
            .await
            .unwrap();
        assert_eq!(
            get(&pool, ended).await.unwrap().unwrap().state,
            SiteState::Reclaiming
        );
    }

    #[tokio::test]
    async fn set_size_tracks_peak() {
        let pool = test_pool().await;
        let id = register(
            &pool,
            &spec(SiteKind::CargoTargetBranch, "/t/leaf", None),
            1,
        )
        .await
        .unwrap();
        set_size(&pool, id, 500, 10).await.unwrap();
        set_size(&pool, id, 900, 20).await.unwrap();
        set_size(&pool, id, 300, 30).await.unwrap();
        let row = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.bytes_last, Some(300));
        assert_eq!(row.bytes_peak, Some(900));
        assert_eq!(row.sized_at, Some(30));
    }

    #[tokio::test]
    async fn list_filters_by_kind_project_and_state() {
        let pool = test_pool().await;
        let a = register(&pool, &spec(SiteKind::Scratch, "/a", Some("p1")), 1)
            .await
            .unwrap();
        let b = register(&pool, &spec(SiteKind::Scratch, "/b", Some("p2")), 1)
            .await
            .unwrap();
        let c = register(&pool, &spec(SiteKind::Log, "/c", Some("p1")), 1)
            .await
            .unwrap();
        set_state(&pool, b, SiteState::Orphan).await.unwrap();
        let ids = |rows: Vec<SiteRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();

        let by_kind = SiteFilter {
            kind: Some(SiteKind::Scratch),
            ..Default::default()
        };
        assert_eq!(ids(list(&pool, &by_kind, 10).await.unwrap()), vec![a, b]);
        let by_project = SiteFilter {
            project: Some("p1".to_string()),
            ..Default::default()
        };
        assert_eq!(ids(list(&pool, &by_project, 10).await.unwrap()), vec![a, c]);
        let by_state = SiteFilter {
            state: Some(SiteState::Orphan),
            ..Default::default()
        };
        assert_eq!(ids(list(&pool, &by_state, 10).await.unwrap()), vec![b]);
        let all_three = SiteFilter {
            kind: Some(SiteKind::Scratch),
            project: Some("p1".to_string()),
            state: Some(SiteState::Live),
        };
        assert_eq!(ids(list(&pool, &all_three, 10).await.unwrap()), vec![a]);
        assert_eq!(
            list(&pool, &SiteFilter::default(), 2).await.unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn held_reason_round_trips() {
        let pool = test_pool().await;
        let mut s = spec(SiteKind::WorktreeBranch, "/wt/leaf", Some("p"));
        s.retention = Retention::Ttl {
            after: Duration::from_secs(3600),
            since: Since::OwnerEnded,
        };
        let id = register(&pool, &s, 1).await.unwrap();
        set_held(&pool, id, Some("held_unmerged")).await.unwrap();
        set_reclaim_at(&pool, id, Some(99)).await.unwrap();
        let row = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.held_reason.as_deref(), Some("held_unmerged"));
        assert_eq!(row.reclaim_at, Some(99));
        assert_eq!(row.retention, s.retention);
        set_held(&pool, id, None).await.unwrap();
        set_reclaim_at(&pool, id, None).await.unwrap();
        let row = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.held_reason, None);
        assert_eq!(row.reclaim_at, None);
    }

    #[tokio::test]
    async fn prune_actions_drops_rows_older_than_365_days() {
        let pool = test_pool().await;
        let now = 400 * DAY;
        for at in [now - 366 * DAY, now - 365 * DAY, now - DAY] {
            let action = ActionRow {
                at,
                resource: "disk".to_string(),
                action: "reclaim".to_string(),
                outcome: Some("skipped:young".to_string()),
                ..Default::default()
            };
            record_action(&pool, &action).await.unwrap();
        }
        assert_eq!(prune_actions(&pool, now).await.unwrap(), 1);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_actions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 2);
    }
}
