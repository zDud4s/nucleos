//! Writing what the distiller extracted: the items of one queue row go through the knowledge doors
//! (record, trial or propose) in one transaction, after the dedup and tombstone checks, and the row
//! is closed with them. Also the read-only tombstone question the area admission asks.

use super::*;

/// Write the extracted items and close the row, all in one transaction. `vectors` is parallel to
/// `items`; an item without one takes the fingerprint path alone. Returns how many items were
/// inserted or proposed, i.e. not skipped as a reconfirmation of a learning already held.
#[allow(clippy::too_many_arguments)]
pub(super) async fn write_items(
    pool: &SqlitePool,
    row: &QueueRow,
    cause: Cause,
    job_id: i64,
    runs: &[i64],
    items: &[Item],
    owner_context: &[String],
    vectors: &[Option<Vec<f32>>],
    model: Option<&str>,
    now: DateTime<Utc>,
) -> Result<usize, sqlx::Error> {
    let sources: Vec<&str> = owner_context.iter().map(String::as_str).collect();
    let mut evidence_list = vec![serde_json::json!({"t": "job", "id": job_id})];
    evidence_list.extend(
        runs.iter()
            .map(|r| serde_json::json!({"t": "run", "id": r})),
    );
    let evidence = serde_json::Value::Array(evidence_list).to_string();
    let reasoning = format!("distilled from job #{job_id} ({})", cause.as_str());

    let subject = Subject {
        cause,
        project_id: &row.project_id,
        evidence: &evidence,
        reasoning: &reasoning,
        sources: &sources,
        model,
    };
    let mut tx = pool.begin().await?;
    let mut proposed_any = false;
    let mut kept = 0usize;
    for (index, item) in items.iter().enumerate() {
        let vector = vectors.get(index).and_then(|v| v.as_deref());
        match write_one_item_at(&mut tx, &subject, item, vector, now).await? {
            Written::Skipped => {}
            Written::Recorded => kept += 1,
            Written::Proposed => {
                proposed_any = true;
                kept += 1;
            }
        }
    }
    close_row(&mut tx, row.id, now, None).await?;
    tx.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    if proposed_any {
        nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    }
    Ok(kept)
}

/// What every item of one queue row shares.
pub(super) struct Subject<'a> {
    pub(super) cause: Cause,
    pub(super) project_id: &'a str,
    pub(super) evidence: &'a str,
    pub(super) reasoning: &'a str,
    pub(super) sources: &'a [&'a str],
    pub(super) model: Option<&'a str>,
}

/// What [`write_one_item`] did with one item.
pub(super) enum Written {
    /// No fingerprint, or a reconfirmation of a learning already held.
    Skipped,
    Recorded,
    Proposed,
}

/// Write one extracted item inside the caller's transaction: dedup against what is held, pick the
/// door, store the vector. `vector` is the item's own embedding, `None` takes the fingerprint path
/// alone.
pub(super) async fn write_one_item(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    subject: &Subject<'_>,
    item: &Item,
    vector: Option<&[f32]>,
) -> sqlx::Result<Written> {
    write_one_item_at(tx, subject, item, vector, Utc::now()).await
}

/// Whether a retired lesson blocks a new one: a `reverted`, `rejected` or `superseded` row with
/// the same fingerprint or a neighbour by embedding (>= the model's `sim_same`), or an `expired` one that
/// ended less than `TRIAL_COOLOFF_DAYS` before `now`. On a hit a `skipped: tombstone` event lands
/// on the matched row. Matching on the F2 `cause_key` waits for the rework writer; no distiller
/// row carries one yet.
async fn tombstoned_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    project_id: &str,
    fingerprint: &str,
    embedded: Option<(&[f32], &str)>,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let cutoff = (now - chrono::Duration::days(crate::knowledge::TRIAL_COOLOFF_DAYS)).to_rfc3339();
    let by_fingerprint: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM knowledge
          WHERE scope_kind = 'project' AND scope_id = ? AND fingerprint = ?
            AND (status IN ('reverted', 'rejected', 'superseded')
                 OR (status = 'expired' AND ended_at > ?))
          ORDER BY id DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(fingerprint)
    .bind(&cutoff)
    .fetch_optional(&mut **tx)
    .await?;
    let mut hit = by_fingerprint;
    if hit.is_none()
        && let Some((vector, model)) = embedded
    {
        let sim_same = crate::embed::Thresholds::for_model(model).sim_same;
        let dead = crate::embed::nearest_in_scope(
            tx,
            "project",
            Some(project_id),
            &["reverted", "rejected", "superseded"],
            model,
            vector,
            &[],
        )
        .await?;
        if let Some((id, similarity)) = dead
            && similarity >= sim_same
        {
            hit = Some(id);
        } else {
            // Expired rows past the cool-off must not compete: an older neighbour would hide a
            // newer one if only the single nearest expired row were checked.
            let stale: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM knowledge
                  WHERE scope_kind = 'project' AND scope_id = ? AND status = 'expired'
                    AND (ended_at IS NULL OR ended_at <= ?)",
            )
            .bind(project_id)
            .bind(&cutoff)
            .fetch_all(&mut **tx)
            .await?;
            if let Some((id, similarity)) = crate::embed::nearest_in_scope(
                tx,
                "project",
                Some(project_id),
                &["expired"],
                model,
                vector,
                &stale,
            )
            .await?
                && similarity >= sim_same
            {
                hit = Some(id);
            }
        }
    }
    let Some(id) = hit else {
        return Ok(false);
    };
    crate::knowledge::note_tombstone_skip_in(tx, id).await?;
    Ok(true)
}

/// Whether a retired row of `scope` blocks the lesson titled `text`: the fingerprint half of
/// [`tombstoned_in_scope_with`], read now. `Ok(Some(id))` is the blocking row.
// The exam chunk is its first non-test caller.
#[allow(dead_code)]
pub(crate) async fn tombstoned_in_scope(
    pool: &SqlitePool,
    scope: &crate::knowledge::Scope,
    text: &str,
) -> sqlx::Result<Option<i64>> {
    tombstoned_in_scope_with(pool, scope, text, "", None, Utc::now()).await
}

/// `tombstoned_in` for any scope, read-only (no skip event): a `reverted`, `rejected` or
/// `superseded` row with the fingerprint of `title`, or with an embedding at `sim_same` of
/// `text_of(title, body)`; an `expired` row blocks only while it ended less than
/// `TRIAL_COOLOFF_DAYS` before `now`. Without an embedder (or when it fails) only the fingerprint
/// half runs.
pub(crate) async fn tombstoned_in_scope_with(
    pool: &SqlitePool,
    scope: &crate::knowledge::Scope,
    title: &str,
    body: &str,
    embedder: Option<&dyn Embedder>,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<i64>> {
    let (scope_kind, scope_id) = scope.columns();
    let scope_id = scope_id.as_deref();
    let cutoff = (now - chrono::Duration::days(crate::knowledge::TRIAL_COOLOFF_DAYS)).to_rfc3339();
    if let Some(fingerprint) = crate::knowledge::title_fingerprint(title) {
        let hit: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM knowledge
              WHERE scope_kind = ? AND scope_id IS ? AND fingerprint = ?
                AND (status IN ('reverted', 'rejected', 'superseded')
                     OR (status = 'expired' AND ended_at > ?))
              ORDER BY id DESC LIMIT 1",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(&fingerprint)
        .bind(&cutoff)
        .fetch_optional(pool)
        .await?;
        if hit.is_some() {
            return Ok(hit);
        }
    }
    let Some(embedder) = embedder else {
        return Ok(None);
    };
    let Ok(vector) = embedder.embed(&crate::embed::text_of(title, body)).await else {
        return Ok(None);
    };
    let model = embedder.model();
    let sim_same = crate::embed::Thresholds::for_model(model).sim_same;
    let mut conn = pool.acquire().await?;
    if let Some((id, similarity)) = crate::embed::nearest_in_scope(
        &mut conn,
        scope_kind,
        scope_id,
        &["reverted", "rejected", "superseded"],
        model,
        &vector,
        &[],
    )
    .await?
        && similarity >= sim_same
    {
        return Ok(Some(id));
    }
    // Expired rows past the cool-off must not compete: an older neighbour would hide a newer one.
    let stale: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM knowledge
          WHERE scope_kind = ? AND scope_id IS ? AND status = 'expired'
            AND (ended_at IS NULL OR ended_at <= ?)",
    )
    .bind(scope_kind)
    .bind(scope_id)
    .bind(&cutoff)
    .fetch_all(&mut *conn)
    .await?;
    if let Some((id, similarity)) = crate::embed::nearest_in_scope(
        &mut conn,
        scope_kind,
        scope_id,
        &["expired"],
        model,
        &vector,
        &stale,
    )
    .await?
        && similarity >= sim_same
    {
        return Ok(Some(id));
    }
    Ok(None)
}

/// `write_one_item` with the clock the tombstone cool-off reads supplied by the caller.
pub(super) async fn write_one_item_at(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    subject: &Subject<'_>,
    item: &Item,
    vector: Option<&[f32]>,
    now: DateTime<Utc>,
) -> sqlx::Result<Written> {
    let Some(fingerprint) = crate::knowledge::title_fingerprint(&item.title) else {
        return Ok(Written::Skipped);
    };
    if crate::knowledge::reconfirm_in(tx, subject.project_id, &fingerprint, subject.evidence)
        .await?
        .is_some()
    {
        return Ok(Written::Skipped);
    }
    let embedded = match (vector, subject.model) {
        (Some(vector), Some(model)) => Some((vector, model)),
        _ => None,
    };
    let mut near: Option<i64> = None;
    if let Some((vector, model)) = embedded {
        let best = crate::embed::nearest_in(tx, subject.project_id, model, vector).await?;
        match dedup_verdict(best, &crate::embed::Thresholds::for_model(model)) {
            Dedup::Same(id) => {
                if crate::knowledge::reconfirm_id_in(tx, id, subject.evidence).await? {
                    return Ok(Written::Skipped);
                }
            }
            Dedup::Near(id) => near = Some(id),
            Dedup::New => {}
        }
    }
    if tombstoned_in(tx, subject.project_id, &fingerprint, embedded, now).await? {
        return Ok(Written::Skipped);
    }
    let points_at = if item.files.is_empty() {
        None
    } else {
        Some(serde_json::json!(item.files).to_string())
    };
    // A learning that quotes the owner's text reaches no prompt without the owner's yes
    // (spec `2026-10-07-fronteira-prompts-design.md` §4): an episode is proposed, not recorded.
    let (kind, by_layer) = door(item.layer);
    let quoted = crate::governance::quote_guard::quotes(
        &format!("{}\n{}", item.title, item.body),
        subject.sources,
    );
    let demoted = quoted && by_layer == Door::Record;
    let how = if quoted { Door::Propose } else { by_layer };
    let declaration = crate::knowledge::Declaration {
        project_id: Some(subject.project_id),
        origin_run_id: None,
        kind,
        title: &item.title,
        body: &item.body,
        reasoning: subject.reasoning,
        supersedes: None,
    };
    let provenance = crate::knowledge::Provenance {
        source: Some("distiller"),
        distill_cause: Some(subject.cause.as_str()),
        evidence: Some(subject.evidence),
        points_at: points_at.as_deref(),
        fingerprint: Some(&fingerprint),
        layer: Some(item.layer),
        ..Default::default()
    };
    let new_id = match how {
        Door::Record => crate::knowledge::record_distilled(tx, &declaration, &provenance).await?,
        Door::Trial => {
            crate::knowledge::record_distilled_trial(tx, &declaration, &provenance).await?
        }
        Door::Propose => {
            crate::knowledge::propose_in_with(tx, declaration, &provenance)
                .await
                .map_err(|e| match e {
                    crate::knowledge::ProposeError::Db(db) => db,
                    _ => sqlx::Error::Protocol("a distilled learning was refused".into()),
                })?
                .0
        }
    };
    if demoted {
        crate::knowledge::arm_trial_in(tx, new_id).await?;
    }
    if quoted {
        crate::knowledge::note_quoted_owner_text_in(tx, new_id).await?;
    }
    if let Some((vector, model)) = embedded {
        crate::embed::store_in(tx, new_id, model, vector).await?;
        if let Some(of_id) = near {
            crate::knowledge::note_near_duplicate_in(tx, new_id, of_id).await?;
        }
    }
    Ok(if matches!(how, Door::Propose) {
        Written::Proposed
    } else {
        Written::Recorded
    })
}

/// Close a queue row: `done`, with `error` as the note it keeps (`None` clears it).
pub(super) async fn close_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    row_id: i64,
    now: DateTime<Utc>,
    error: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE distill_queue SET status = ?, finished_at = ?, error = ?
          WHERE id = ? AND status = ?",
    )
    .bind(STATUS_DONE)
    .bind(now.to_rfc3339())
    .bind(error)
    .bind(row_id)
    .bind(STATUS_RUNNING)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
