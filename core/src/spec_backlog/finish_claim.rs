//! The per-project claim that keeps two finishes from deciding for one project at once.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

/// Projects with a finish deciding what to do in this process; a pass that only waits on its trees
/// holds no claim (`gate`).
static CLAIMS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Held while a finish decides for a project; released on drop.
#[derive(Debug)]
pub struct FinishClaim {
    project_id: String,
}

impl FinishClaim {
    pub(super) fn project_id(&self) -> &str {
        &self.project_id
    }
}

impl Drop for FinishClaim {
    fn drop(&mut self) {
        // A poisoned lock still holds a valid set: take it and release the claim.
        CLAIMS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.project_id);
    }
}

/// Claims a project for one finish; `None` when one is already running.
pub fn claim_project(project_id: &str) -> Option<FinishClaim> {
    let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    claims.insert(project_id.to_owned()).then(|| FinishClaim {
        project_id: project_id.to_owned(),
    })
}
