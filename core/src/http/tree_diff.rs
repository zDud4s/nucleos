//! `GET /trees/{id}/diff?branch=<name>`: what one branch of a tree changed against the tree's
//! feature branch, as plain text in `git diff` format (the Trees screen's "View diff").
//!
//! `branch` is never handed to git as the caller wrote it. It must name a branch of this tree's
//! manifest (its manifest name or its recorded `git_branch`), and what git receives is the
//! recorded `git_branch`; anything else is a 404. That is what keeps a path, a ref of another
//! repository's choosing or a leading `-` out of the command line. Admin only: it is code, so it
//! is not in `auth::READ_ONLY_ROUTES`.

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/trees/{id}/diff", get(get_tree_diff))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct DiffQuery {
    branch: Option<String>,
}

/// The git branch of the manifest branch `asked` names, if this tree has one.
fn recorded_git_branch(manifest: &crate::tree_job::model::Manifest, asked: &str) -> Option<String> {
    manifest
        .branches
        .values()
        .find(|branch| branch.name == asked || branch.git_branch.as_deref() == Some(asked))
        .and_then(|branch| branch.git_branch.clone())
}

async fn get_tree_diff(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DiffQuery>,
) -> Result<String, StatusCode> {
    let asked = query.branch.unwrap_or_default();
    if asked.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let job = crate::tree_job::store::load(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a tree job for its diff failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    let feature = job
        .feature_branch
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| job.manifest.feature_branch.clone());
    let branch = recorded_git_branch(&job.manifest, &asked).ok_or(StatusCode::NOT_FOUND)?;
    let root = std::path::PathBuf::from(&job.manifest.project_root);

    tokio::task::spawn_blocking(move || inspect::diff_range(&root, &feature, &branch))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(inspect_status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::{Branch, Manifest};

    #[test]
    fn only_a_recorded_branch_resolves() {
        let mut manifest = Manifest::new("t1", "feat/t1", "goal", "/p", &[]);
        let mut branch = Branch::new("alpha", &[], "core", None);
        branch.git_branch = Some("tree/t1/alpha".to_owned());
        manifest.branches.insert("alpha".to_owned(), branch);
        manifest
            .branches
            .insert("beta".to_owned(), Branch::new("beta", &[], "core", None));

        assert_eq!(
            recorded_git_branch(&manifest, "alpha").as_deref(),
            Some("tree/t1/alpha")
        );
        assert_eq!(
            recorded_git_branch(&manifest, "tree/t1/alpha").as_deref(),
            Some("tree/t1/alpha")
        );
        assert_eq!(recorded_git_branch(&manifest, "beta"), None);
        assert_eq!(recorded_git_branch(&manifest, "--output=x"), None);
        assert_eq!(recorded_git_branch(&manifest, "master"), None);
    }
}
