//! `record_discards`: the resolver pass that works out what a published resolution left behind and
//! writes it on its `vcs_requests` row. Moved out of `resolver.rs`; the loop there only calls it.

/// One published resolution whose cost has not been worked out yet.
#[derive(sqlx::FromRow)]
struct Published {
    id: i64,
    project_id: String,
    project_root: String,
    /// The merge commit the queue put on the target branch. Everything the computation needs hangs
    /// off it by sha — `^2` is the resolution, `^2^2` is the branch it was asked to bring in — which
    /// is what lets this run after the worktree GC has deleted the resolution's branch by name.
    result_sha: String,
}

/// How `vcs_requests.discarded` starts when the loss could not be worked out: neither `'nothing'`
/// nor a list of what is missing. The analytics page counts such a row as neither (metric 2).
pub const DISCARDED_UNKNOWN: &str = "could not be worked out: ";

/// Works out what ONE published resolution left behind, and writes it on the row.
///
/// **Separate from the merge that published it, and not for tidiness.** The queue's contract is that
/// a repository is held for the length of a git command; this reads a `git show` per changed file,
/// which for a long-lived branch is hundreds of them. Doing it inside the claim would hold every
/// other operation on that repository behind an accounting pass nobody is waiting for.
///
/// **It runs even when the kill switch is engaged**, and that is the point rather than an oversight.
/// The switch stops the daemon STARTING work; this starts nothing — it reads commits that are already
/// in the repository and writes one row. The moment somebody pulls the emergency stop is also the
/// moment they most want to know what the last resolution cost.
///
/// A failure to work it out is written into the column rather than left NULL to be retried for ever.
/// One attempt, like the resolution itself: a repository that has moved away does not come back by
/// being asked every minute, and a column that always holds an answer — even "could not" — is one a
/// reader can act on.
///
/// Takes the pool and not the `AppState`, which is not tidiness: this pass starts nothing, so the
/// runner, the run handles and the kill switch are all things it has no business reaching. The
/// narrower argument is also what lets it be tested without an agent runner.
pub(super) async fn record_discards(pool: &sqlx::SqlitePool) {
    let candidate: Option<Published> = match sqlx::query_as(
        "SELECT id, project_id, project_root, result_sha
           FROM vcs_requests
          WHERE from_resolution = 1
            AND status = 'succeeded'
            AND result_sha IS NOT NULL
            AND discarded IS NULL
          ORDER BY id
          LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    {
        Ok(candidate) => candidate,
        Err(error) => {
            tracing::warn!(%error, "resolver: could not look for resolutions to account for");
            return;
        }
    };
    let Some(published) = candidate else {
        return;
    };

    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    let record = match crate::execution::git_exec::discarded_by_resolution(
        std::path::Path::new(&published.project_root),
        &published.result_sha,
        deadline,
    )
    .await
    {
        Ok(record) => record,
        Err(reason) => {
            tracing::warn!(
                vcs_request_id = published.id,
                %reason,
                "resolver: what a published resolution discarded could not be worked out"
            );
            format!("{DISCARDED_UNKNOWN}{reason}")
        }
    };

    if let Err(error) = sqlx::query("UPDATE vcs_requests SET discarded = ? WHERE id = ?")
        .bind(&record)
        .bind(published.id)
        .execute(pool)
        .await
    {
        tracing::warn!(
            vcs_request_id = published.id,
            %error,
            "resolver: what a published resolution discarded could not be recorded"
        );
        return;
    }

    // **Only when something was actually lost.** A feed row IS a notification, and one saying
    // "nothing was lost" after every resolution trains its reader to skip the line that one day
    // says otherwise.
    if record.starts_with("nothing") {
        return;
    }
    let headline = record.lines().next().unwrap_or(&record);
    let _ = crate::feed::append(
        pool,
        Some(published.project_id.as_str()),
        "vcs_resolution_discarded",
        &format!(
            "vcs request {} published a resolution: {headline}",
            published.id
        ),
        None,
        Some(&crate::feed::Subject::Vcs(published.id)),
    )
    .await;
}
