//! Lessons shared between the machines of a project: which rows may leave this machine, and how a
//! lesson another machine confirmed enters the store. The transport is `central::context::lessons`.

use super::*;
use sqlx::SqliteConnection;

/// The `source` of a row that came from another machine. Such a row is never published again.
pub const SOURCE_SHARED: &str = "shared";

/// The text of a lesson that travels. No run ids, evidence or counters: they only mean something on
/// the machine that measured them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedText {
    pub layer: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub fingerprint: Option<String>,
}

/// A local lesson that may be shared.
#[derive(Debug, Clone)]
pub struct Shareable {
    pub id: i64,
    pub project_id: String,
    pub text: SharedText,
}

/// The lessons of this machine's projects that may reach the others: in force, CONFIRMED (a lesson
/// on trial was approved by nobody), about the project and not about a person, and a fact or a way
/// of working (an episode is one machine's measurement). Machine, area, team, agent, job and
/// observation scopes stay private.
pub async fn shareable(pool: &SqlitePool) -> sqlx::Result<Vec<Shareable>> {
    type Row = (i64, String, String, String, String, String, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, scope_id, layer, kind, title, body, fingerprint FROM knowledge
          WHERE scope_kind = 'project' AND status = 'active' AND trial = 0
            AND layer IN ('semantic', 'procedural') AND about IS NULL AND source <> ?
            AND scope_id IN (SELECT project_id FROM autopilot_state)
          ORDER BY id",
    )
    .bind(SOURCE_SHARED)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, project_id, layer, kind, title, body, fingerprint)| Shareable {
                id,
                project_id,
                text: SharedText {
                    layer,
                    kind,
                    title,
                    body,
                    fingerprint,
                },
            },
        )
        .collect())
}

/// Whether this binary can hold the text: a shareable layer and a known kind.
pub fn is_valid_shared(text: &SharedText) -> bool {
    matches!(
        Layer::parse(&text.layer),
        Some(Layer::Semantic | Layer::Procedural)
    ) && Kind::parse(&text.kind).is_some()
        && !text.title.trim().is_empty()
        && !text.body.trim().is_empty()
}

async fn event(
    conn: &mut SqliteConnection,
    id: i64,
    from: Option<&str>,
    to: &str,
    note: &str,
    at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO knowledge_events (knowledge_id, from_status, to_status, note, at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(from)
    .bind(to)
    .bind(note)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Takes a lesson confirmed on `origin` into the project's brain and returns the row that now
/// stands for it here:
///
/// - the owner of this machine already said no to the same lesson: that row, still ended;
/// - a confirmed row already says it: that row, untouched;
/// - otherwise a new active row. A local twin still on trial is archived into it, since the shared
///   one is confirmed and the trial could expire.
///
/// "The same lesson" is the store's own identity: the fingerprint, else the title.
pub async fn adopt_shared_in(
    conn: &mut SqliteConnection,
    project_id: &str,
    text: &SharedText,
    origin: &str,
) -> sqlx::Result<i64> {
    let twins: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT id, status, trial FROM knowledge
          WHERE scope_kind = 'project' AND scope_id = ?
            AND status IN ('active', 'rejected', 'reverted')
            AND (fingerprint = ? OR LOWER(TRIM(title)) = LOWER(TRIM(?)))
          ORDER BY id DESC",
    )
    .bind(project_id)
    .bind(&text.fingerprint)
    .bind(&text.title)
    .fetch_all(&mut *conn)
    .await?;
    if let Some((id, ..)) = twins
        .iter()
        .find(|(_, s, trial)| s == "active" && *trial == 0)
    {
        return Ok(*id);
    }
    if let Some((id, ..)) = twins.iter().find(|(_, status, _)| status != "active") {
        return Ok(*id);
    }
    let now = chrono::Utc::now().to_rfc3339();
    let folder_id = crate::brain_folders::default_for(conn, "project", Some(project_id))
        .await
        .map_err(sqlx::Error::from)?;
    let id = sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status,
            created_at, activated_at, folder_id)
         VALUES (?, 'project', ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?)",
    )
    .bind(&text.layer)
    .bind(project_id)
    .bind(SOURCE_SHARED)
    .bind(&text.kind)
    .bind(&text.title)
    .bind(&text.body)
    .bind(&text.fingerprint)
    .bind(&now)
    .bind(&now)
    .bind(folder_id)
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();
    let note = format!("shared by machine {origin}");
    event(conn, id, None, "active", &note, &now).await?;
    for (twin, ..) in &twins {
        sqlx::query("UPDATE knowledge SET status = 'archived', ended_at = ? WHERE id = ?")
            .bind(&now)
            .bind(twin)
            .execute(&mut *conn)
            .await?;
        let note = format!("merged into {id}, confirmed on another machine");
        crate::transition::record(
            &mut *conn,
            "knowledge",
            twin,
            Some("active"),
            "archived",
            "shared_merged",
            None,
        )
        .await?;
        event(conn, *twin, Some("active"), "archived", &note, &now).await?;
    }
    Ok(id)
}

/// Ends a copy another machine shared. Only a row that came from outside and is still in force:
/// this machine's own lessons, and what its owner already ended, are never touched.
pub async fn end_shared_in(
    conn: &mut SqliteConnection,
    id: i64,
    status: &str,
    note: &str,
) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let done = sqlx::query(
        "UPDATE knowledge SET status = ?, ended_at = ?
          WHERE id = ? AND status = 'active' AND source = ?",
    )
    .bind(status)
    .bind(&now)
    .bind(id)
    .bind(SOURCE_SHARED)
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    crate::transition::record(
        &mut *conn,
        "knowledge",
        id,
        Some("active"),
        status,
        "shared_ended",
        None,
    )
    .await?;
    event(conn, id, Some("active"), status, note, &now).await?;
    Ok(true)
}

/// Whether the row is in force.
pub async fn is_active_in(conn: &mut SqliteConnection, id: i64) -> sqlx::Result<bool> {
    let row: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM knowledge WHERE id = ? AND status = 'active'")
            .bind(id)
            .fetch_optional(conn)
            .await?;
    Ok(row.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_shared_lesson_says_in_the_prompt_that_it_came_from_another_machine() {
        let pool = crate::testdb::fresh_pool().await;
        let text = SharedText {
            layer: "semantic".into(),
            kind: "memory".into(),
            title: "Leases expire".into(),
            body: "A stolen lease is not a failure.".into(),
            fingerprint: None,
        };
        let mut conn = pool.acquire().await.unwrap();
        adopt_shared_in(&mut conn, "app", &text, "node-a")
            .await
            .unwrap();
        drop(conn);
        let scope = Scope::Project("app".into());
        let (rows, _) = list(&pool, Listing::Scope(&scope), Window::default())
            .await
            .unwrap();
        assert_eq!(
            super::super::select::item_piece(&rows[0], 100),
            "\n- [semantic] (confirmed on another machine of this project) Leases expire: \
             A stolen lease is not a failure."
        );
    }
}
