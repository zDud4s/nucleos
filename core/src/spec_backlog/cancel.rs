//! Cancelling a finish, and lifting the cancel when a new request names the specs again.

use sqlx::SqlitePool;

use super::finish::{FinishScope, adoptable_tree};
use super::model::{Spec, SpecKind, SpecStatus};
use super::store::{self, StoreError};

/// What a finish cancel names: every spec of a project, some specs by id, or both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CancelTarget {
    pub project_id: Option<String>,
    pub spec_ids: Vec<String>,
}

/// How a finish cancel landed, each list sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CancelReport {
    /// No finish pass launches these until a later finish request names them again.
    pub cancelled: Vec<String>,
    /// Already have an open tree, which the cancel leaves alone.
    pub already_launched: Vec<String>,
}

/// Stops every finish pass, the running one and the sweeper's included, from launching the named
/// specs that have no tree yet. A spec with an open tree is only reported. A project cancel takes
/// its done, abandoned, review and note specs out of the count (none is ever launched) and drops
/// the project's finish intent, so the sweeper does not come back for it. An unknown spec id is
/// refused before anything is written.
pub async fn cancel_finish(
    pool: &SqlitePool,
    target: &CancelTarget,
) -> Result<CancelReport, StoreError> {
    let mut specs: Vec<Spec> = Vec::new();
    if let Some(project_id) = &target.project_id {
        for spec in store::list_specs_by_project(pool, Some(project_id)).await? {
            if !matches!(spec.status, SpecStatus::Done | SpecStatus::Abandoned)
                && !matches!(spec.kind, SpecKind::Review | SpecKind::Note)
            {
                specs.push(spec);
            }
        }
    }
    for spec_id in &target.spec_ids {
        let spec = store::get_spec(pool, spec_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("spec {spec_id}")))?;
        specs.push(spec);
    }
    let mut report = CancelReport::default();
    for spec in specs {
        if adoptable_tree(&spec).is_some() {
            report.already_launched.push(spec.id);
        } else {
            report.cancelled.push(spec.id);
        }
    }
    for list in [&mut report.cancelled, &mut report.already_launched] {
        list.sort();
        list.dedup();
    }
    store::cancel_finish(pool, &report.cancelled).await?;
    if let Some(project_id) = &target.project_id {
        store::drop_finish_intent(pool, project_id).await?;
    }
    Ok(report)
}

/// Lifts the finish cancel of the specs a new finish request names: the one spec, or every spec of
/// the project. Only a request lifts it; a sweeper pass never does.
pub async fn lift_cancel(pool: &SqlitePool, scope: &FinishScope) -> Result<(), StoreError> {
    match scope {
        FinishScope::All { project_id } => {
            store::clear_project_finish_cancels(pool, project_id.as_deref()).await
        }
        FinishScope::One { spec_id } => {
            store::clear_finish_cancels(pool, std::slice::from_ref(spec_id)).await
        }
    }
}
