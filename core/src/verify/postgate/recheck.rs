//! Confirming a red in `postgate_state`: the commands that failed (`red_commands`), the flake
//! recheck's outcomes and the bisection probe's claim, ticket and result. The parent module still
//! owns the row and the red report that ends this phase; its callers keep using these as
//! `postgate::<name>`.

use sqlx::SqlitePool;

use super::{Colour, decode_list, probe_text, record_transition};
use crate::transition::postgate_log::{REASON_FLAKE, read_before, record_phase};
use crate::verify::bisect::Probe;

/// Records the commands of the units that failed in the gate running for `sha`, ahead of
/// `finish_red`: the recheck and the probes must cover them. A `sha` that is not running changes
/// nothing.
pub async fn set_red_commands(
    pool: &SqlitePool,
    project_id: &str,
    sha: &str,
    commands: &[Vec<String>],
) -> sqlx::Result<()> {
    let encoded = serde_json::to_string(commands).unwrap_or_else(|_| "[]".to_owned());
    sqlx::query(
        "UPDATE postgate_state SET red_commands = ?, updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND running_sha = ?",
    )
    .bind(encoded)
    .bind(project_id)
    .bind(sha)
    .execute(pool)
    .await?;
    Ok(())
}

/// The commands `set_red_commands` stored last; empty when none were recorded.
pub async fn red_commands(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Vec<Vec<String>>> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT red_commands FROM postgate_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    Ok(stored
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

/// The recheck on `red_sha` passed: the red was not the target's, so `red_sha` counts as green and
/// everything about the red is cleared. Nobody is told. Refused (`false`) unless the
/// project is in the flake-check phase for exactly that sha. Writes the `→ green` transition in
/// the same transaction when the project was red.
///
/// A tip gate beside the flake-check may already have published a later green: `last_green_sha`
/// then differs from the red's base and stays, so this never rolls a green back.
pub async fn flake_green(pool: &SqlitePool, project_id: &str, red_sha: &str) -> sqlx::Result<bool> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let before = read_before(&mut tx, project_id).await?;
    let done = sqlx::query(
        "UPDATE postgate_state SET \
             last_green_sha = CASE \
                 WHEN last_green_sha IS NOT red_base_sha THEN last_green_sha ELSE ? END, \
             red_groups = '[]', red_since_sha = NULL, \
             red_phase = NULL, red_sha = NULL, red_base_sha = NULL, probe_sha = NULL, \
             probe_request_id = NULL, probes = '[]', reported_sha = NULL, culprit_sha = NULL, \
             candidates = '[]', also_suspect = '[]', \
             updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND red_phase = 'flake_check' AND red_sha = ?",
    )
    .bind(red_sha)
    .bind(project_id)
    .bind(red_sha)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    crate::transition::record(
        &mut *tx,
        "postgate",
        project_id,
        Some("flake_check"),
        "green",
        "flake",
        None,
    )
    .await?;
    record_transition(
        &mut tx,
        project_id,
        before.red,
        Colour::Green,
        Some(red_sha),
        &[],
        REASON_FLAKE,
        before.reverted,
    )
    .await?;
    tx.commit().await?;
    crate::execution::vcs::release_awaiting_gate(pool, project_id).await;
    Ok(true)
}

/// The recheck on `red_sha` ended without a verdict (errored, timed out, infra): the red is not
/// confirmed, so it is cleared like a flake but NOT counted green (`last_green_sha` stays), nobody
/// is told and no bisection starts. When the tip is the sha last attempted, `unmeasured_runs` earns
/// it the one retry `unmeasured_retry_due` grants, so a fresh tip gate follows through the
/// ordinary path. Refused (`false`) unless the project is in the flake-check phase for `red_sha`.
pub async fn flake_unfinished(
    pool: &SqlitePool,
    project_id: &str,
    red_sha: &str,
) -> sqlx::Result<bool> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let before = read_before(&mut tx, project_id).await?;
    let done = sqlx::query(
        "UPDATE postgate_state SET \
             unmeasured_runs = CASE WHEN last_attempted_sha = red_sha \
                 THEN unmeasured_runs + 1 ELSE unmeasured_runs END, \
             red_groups = '[]', red_since_sha = NULL, \
             red_phase = NULL, red_sha = NULL, red_base_sha = NULL, probe_sha = NULL, \
             probe_request_id = NULL, probes = '[]', reported_sha = NULL, culprit_sha = NULL, \
             candidates = '[]', also_suspect = '[]', \
             updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND red_phase = 'flake_check' AND red_sha = ?",
    )
    .bind(project_id)
    .bind(red_sha)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    crate::transition::record(
        &mut *tx,
        "postgate",
        project_id,
        Some("flake_check"),
        "unfinished",
        "gate_unfinished",
        None,
    )
    .await?;
    record_transition(
        &mut tx,
        project_id,
        before.red,
        Colour::Green,
        Some(red_sha),
        &[],
        "unfinished",
        before.reverted,
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// The recheck on `red_sha` did not clear it: move to the bisection with no probes recorded.
/// Refused (`false`) unless the project is in the flake-check phase for exactly that sha.
pub async fn begin_bisect(
    pool: &SqlitePool,
    project_id: &str,
    red_sha: &str,
) -> sqlx::Result<bool> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let done = sqlx::query(
        "UPDATE postgate_state SET \
             red_phase = 'bisect', probe_sha = NULL, probe_request_id = NULL, probes = '[]', \
             updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND red_phase = 'flake_check' AND red_sha = ?",
    )
    .bind(project_id)
    .bind(red_sha)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    record_phase(
        &mut tx,
        project_id,
        Some("flake_check"),
        "bisect",
        "recheck_red",
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Claims `sha` as the probe being run. One probe at a time: refused (`false`) while another is
/// claimed, or when no red is being handled.
pub async fn claim_probe(pool: &SqlitePool, project_id: &str, sha: &str) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE postgate_state SET \
             probe_sha = ?, probe_request_id = NULL, updated_at = CURRENT_TIMESTAMP, \
             submit_floor = (SELECT COALESCE(MAX(id), 0) FROM verify_requests) \
         WHERE project_id = ? AND red_phase IS NOT NULL AND probe_sha IS NULL",
    )
    .bind(sha)
    .bind(project_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Stores the verify ticket of the probe claimed for `sha`. Refused (`false`) when `sha` is not
/// the claimed probe or it already has a ticket, so a restart follows the ticket instead of
/// submitting another.
pub async fn set_probe_request(
    pool: &SqlitePool,
    project_id: &str,
    sha: &str,
    request_id: i64,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE postgate_state SET probe_request_id = ?, updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND probe_sha = ? AND probe_request_id IS NULL",
    )
    .bind(request_id)
    .bind(project_id)
    .bind(sha)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Appends the result of the probe claimed for `sha` and frees the probe slot. Refused (`false`)
/// outside the bisect phase or for a sha that is not the claimed probe. The stored list is read and
/// rewritten in one transaction, and the write only lands if the list is still what was read.
pub async fn record_probe(
    pool: &SqlitePool,
    project_id: &str,
    sha: &str,
    probe: Probe,
) -> sqlx::Result<bool> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT probes FROM postgate_state \
         WHERE project_id = ? AND red_phase = 'bisect' AND probe_sha = ?",
    )
    .bind(project_id)
    .bind(sha)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(stored) = stored else {
        return Ok(false);
    };
    let mut pairs: Vec<(String, String)> = decode_list(project_id, "probes", &stored);
    pairs.push((sha.to_owned(), probe_text(probe).to_owned()));
    let encoded = serde_json::to_string(&pairs).unwrap_or_else(|_| "[]".to_owned());
    let done = sqlx::query(
        "UPDATE postgate_state SET \
             probes = ?, probe_sha = NULL, probe_request_id = NULL, \
             updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND red_phase = 'bisect' AND probe_sha = ? AND probes = ?",
    )
    .bind(encoded)
    .bind(project_id)
    .bind(sha)
    .bind(&stored)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}
