//! A branch gated against one master tip and merged cleanly onto a later one.
//!
//! A conflict resolution passes its gate on a tree born on the merge target's tip `T0`. While it
//! waits, master moves to `T1`; the queue recomputes the merge and, when it is clean, its scope gate
//! sees only the branch's own diff. This module names what else must be measured: the files master
//! changed in `T0..T1`, so a break the new master commits cause in what the branch touches is still
//! caught, without paying for the full gate.

use super::*;

/// The most master-delta paths a scoped gate takes. A wider move is cheaper to measure whole.
pub(super) const DELTA_CAP: usize = 200;

/// What master did since the request's branch was gated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MasterDelta {
    /// Not known to have moved (no recorded tip, or the tip is where it was): today's scope gate.
    Unmoved,
    /// Master moved and these files changed. Never empty.
    Files(Vec<String>),
    /// The move is too wide (over `DELTA_CAP`) or could not be read: the full gate decides.
    Wide,
}

impl MasterDelta {
    /// Sorts a listing into a `MasterDelta`; the cap lives here so it is tested in one place.
    pub(crate) fn from_files(files: Vec<String>) -> Self {
        match files.len() {
            0 => Self::Unmoved,
            n if n > DELTA_CAP => Self::Wide,
            _ => Self::Files(files),
        }
    }
}

/// The master tip a resolution's tree was born on (`worktrees.base_sha`: a resolution is opened on
/// the merge's target), found through the escalated request this landing resolves. `None` for any
/// request that is not a resolution's landing, or whose worktree row never recorded a base.
pub(super) async fn gated_against(pool: &sqlx::SqlitePool, request_id: i64) -> Option<String> {
    sqlx::query_scalar(
        "SELECT w.base_sha
           FROM vcs_requests AS c
           JOIN runs AS r ON r.id = c.resolution_run_id
           JOIN worktrees AS w ON w.owner_kind = 'run' AND w.path = r.cwd
          WHERE c.resolved_by = ? AND w.base_sha IS NOT NULL
          ORDER BY w.created_at DESC
          LIMIT 1",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// What master changed between the tip `request` was gated against and `tip`, the target the merge
/// was just computed on. Only a resolution's landing carries a recorded tip, so any other request is
/// `Unmoved` and keeps today's behaviour. A listing git refuses (`T0` pruned or unrelated) is `Wide`:
/// not knowing what moved is a reason to measure everything.
pub(super) async fn master_delta(
    pool: Option<&sqlx::SqlitePool>,
    request: &crate::execution::vcs::ClaimedRequest,
    project_root: &Path,
    tip: &str,
    deadline: std::time::Instant,
) -> MasterDelta {
    if !request.from_resolution {
        return MasterDelta::Unmoved;
    }
    let Some(pool) = pool else {
        return MasterDelta::Unmoved;
    };
    let Some(gated) = gated_against(pool, request.id).await else {
        return MasterDelta::Unmoved;
    };
    if gated == tip {
        return MasterDelta::Unmoved;
    }
    match super::changed::changed_between(project_root, &gated, tip, deadline).await {
        Ok(files) => MasterDelta::from_files(files),
        Err(reason) => {
            tracing::warn!(
                vcs_request_id = request.id,
                %reason,
                "could not list what master changed since the resolution was gated; measuring with the full gate"
            );
            MasterDelta::Wide
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delta_is_sorted_by_its_size() {
        assert_eq!(MasterDelta::from_files(Vec::new()), MasterDelta::Unmoved);
        let few: Vec<String> = (0..DELTA_CAP).map(|n| format!("f{n}")).collect();
        assert_eq!(
            MasterDelta::from_files(few.clone()),
            MasterDelta::Files(few)
        );
        let many: Vec<String> = (0..=DELTA_CAP).map(|n| format!("f{n}")).collect();
        assert_eq!(MasterDelta::from_files(many), MasterDelta::Wide);
    }

    #[tokio::test]
    async fn only_a_resolutions_landing_knows_the_tip_it_was_gated_against() {
        let pool = crate::testdb::fresh_pool().await;
        let request = crate::execution::vcs::ClaimedRequest {
            id: 9,
            op: crate::execution::vcs::Op::Merge {
                source: "feat/x".into(),
                target: "master".into(),
            },
            project_id: "alpha".to_owned(),
            project_root: ".".to_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let delta = master_delta(Some(&pool), &request, Path::new("."), "abc", deadline).await;
        assert_eq!(delta, MasterDelta::Unmoved);
        assert_eq!(gated_against(&pool, 9).await, None);
    }
}
