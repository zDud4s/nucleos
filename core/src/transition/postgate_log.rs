//! What the post-merge gate logs about its moves: the colour changes of `postgate_transitions` with
//! their reader, and the red-handling phase changes of the transition log.

use sqlx::SqlitePool;

use crate::verify::postgate::decode_list;

/// A project's post-merge gate colour, as `postgate_transitions.to_state` spells it.
///
/// Red means `red_groups` is not empty: the same reading `State::red_groups` gives, and the one
/// thing every write of `verify::postgate` already sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colour {
    Red,
    Green,
}

impl Colour {
    fn as_str(self) -> &'static str {
        match self {
            Colour::Red => "red",
            Colour::Green => "green",
        }
    }
}

/// `postgate_transitions.reason` values.
pub(crate) const REASON_GATE: &str = "gate";
pub(crate) const REASON_FLAKE: &str = "flake";
pub(crate) const REASON_COVERED: &str = "covered";

/// What a colour-changing write reads inside its transaction, before its UPDATE.
pub(crate) struct Before {
    pub(crate) red: bool,
    /// The red being closed ended with the daemon's revert of its culprit published: a revert
    /// was started for exactly the culprit (`revert_merge_sha = culprit_sha`) and the queue
    /// recorded its commit (`revert_sha`). Only read by the writes that turn a project green.
    pub(crate) reverted: bool,
}

/// `postgate_state`: red_groups, culprit_sha, revert_merge_sha, revert_sha.
type BeforeRow = (String, Option<String>, Option<String>, Option<String>);

pub(crate) async fn read_before(
    conn: &mut sqlx::SqliteConnection,
    project_id: &str,
) -> sqlx::Result<Before> {
    let row: Option<BeforeRow> = sqlx::query_as(
        "SELECT red_groups, culprit_sha, revert_merge_sha, revert_sha \
         FROM postgate_state WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        // No row yet: a project the gate never judged is green.
        None => Before {
            red: false,
            reverted: false,
        },
        Some((groups, culprit, revert_merge, revert_sha)) => Before {
            red: !decode_list::<String>(project_id, "red_groups", &groups).is_empty(),
            reverted: revert_sha.is_some() && culprit.is_some() && culprit == revert_merge,
        },
    })
}

/// Appends the change to `postgate_transitions` when the colour moved, inside the caller's
/// transaction. `Ok(false)`, nothing written, when it did not.
///
/// Called only after the caller's compare-and-set UPDATE affected a row, so a refused or
/// repeated call never reaches it and cannot duplicate a row.
// Eight plain columns of one row; a struct used once would only rename them.
#[allow(clippy::too_many_arguments)]
pub async fn record_transition(
    conn: &mut sqlx::SqliteConnection,
    project_id: &str,
    was_red: bool,
    to: Colour,
    sha: Option<&str>,
    groups: &[String],
    reason: &str,
    reverted: bool,
) -> sqlx::Result<bool> {
    if was_red == (to == Colour::Red) {
        return Ok(false);
    }
    let encoded = serde_json::to_string(groups).unwrap_or_else(|_| "[]".to_owned());
    sqlx::query(
        "INSERT INTO postgate_transitions \
             (project_id, at, to_state, sha, red_groups, reason, reverted) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(to.as_str())
    .bind(sha)
    .bind(encoded)
    .bind(reason)
    .bind(i64::from(reverted))
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

/// One `postgate_transitions` row, as `history` hands it to a reader.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Transition {
    pub at: String,
    pub to_state: String,
    pub sha: Option<String>,
    pub red_groups: Vec<String>,
    pub reason: Option<String>,
    pub reverted: bool,
}

/// `at, to_state, sha, red_groups, reason, reverted`, as stored.
type TransitionColumns = (String, String, Option<String>, String, Option<String>, bool);

/// The newest `limit` colour changes of `project_id`, newest first.
pub async fn history(
    pool: &SqlitePool,
    project_id: &str,
    limit: i64,
) -> sqlx::Result<Vec<Transition>> {
    let rows: Vec<TransitionColumns> = sqlx::query_as(
        "SELECT at, to_state, sha, red_groups, reason, reverted \
         FROM postgate_transitions WHERE project_id = ? \
         ORDER BY at DESC, id DESC LIMIT ?",
    )
    .bind(project_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(at, to_state, sha, groups, reason, reverted)| Transition {
            at,
            to_state,
            sha,
            red_groups: decode_list(project_id, "red_groups", &groups),
            reason,
            reverted,
        })
        .collect())
}

/// The red-handling phase the row of `project_id` is in, or `None` outside one.
pub(crate) async fn phase_of(
    conn: &mut sqlx::SqliteConnection,
    project_id: &str,
) -> sqlx::Result<Option<String>> {
    let phase: Option<Option<String>> =
        sqlx::query_scalar("SELECT red_phase FROM postgate_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(conn)
            .await?;
    Ok(phase.flatten())
}

/// Logs a move of the red-handling phase. A `from` of `None` is no phase change and logs nothing.
pub(crate) async fn record_phase(
    conn: &mut sqlx::SqliteConnection,
    project_id: &str,
    from: Option<&str>,
    to: &str,
    cause: &str,
) -> sqlx::Result<()> {
    if let Some(from) = from {
        crate::transition::record(conn, "postgate", project_id, Some(from), to, cause, None)
            .await?;
    }
    Ok(())
}
