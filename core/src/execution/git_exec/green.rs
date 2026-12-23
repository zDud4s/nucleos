//! Which published green shas of the post-land gate can free a push of the integration branch.

use super::*;

/// The newest published green sha that is `sha` or contains it (`git merge-base --is-ancestor`).
///
/// A green on a sha that does not contain `sha` (older or unrelated) never frees it, and a red on
/// `sha` alone does not matter when a green descendant exists. When both published greens
/// (`last_green_sha`, `covered_sha`) qualify, the one that descends from the other wins.
pub(super) async fn green_descendant(
    state: &crate::verify::postgate::State,
    project_root: &Path,
    sha: &str,
    deadline: std::time::Instant,
) -> Option<String> {
    let mut best: Option<String> = None;
    for green in [
        state.last_green_sha.as_deref(),
        state.covered_sha.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if best.as_deref() == Some(green) {
            continue;
        }
        let contains_sha = green == sha
            || is_ancestor(project_root, sha, green, deadline)
                .await
                .unwrap_or(false);
        if !contains_sha {
            continue;
        }
        let newer = match best.as_deref() {
            None => true,
            Some(current) => is_ancestor(project_root, current, green, deadline)
                .await
                .unwrap_or(false),
        };
        if newer {
            best = Some(green.to_owned());
        }
    }
    best
}

/// The newest published green sha that is a strict ancestor of `tip` and ahead of the remote's
/// `branch`, when there is one: the part of a parked push that can already go out.
///
/// Ahead of the remote means the remote-tracking ref is a strict ancestor of the green (a branch the
/// remote does not have yet counts as behind everything). A green the remote already holds, or that
/// the remote has passed, is `None`, so a re-driven request pushes nothing twice.
pub(super) async fn green_behind_tip(
    state: &crate::verify::postgate::State,
    project_root: &Path,
    remote: &str,
    branch: &str,
    tip: &str,
    deadline: std::time::Instant,
) -> Option<String> {
    let mut best: Option<String> = None;
    for green in [
        state.last_green_sha.as_deref(),
        state.covered_sha.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if green == tip || best.as_deref() == Some(green) {
            continue;
        }
        if !is_ancestor(project_root, green, tip, deadline)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        let newer = match best.as_deref() {
            None => true,
            Some(current) => is_ancestor(project_root, current, green, deadline)
                .await
                .unwrap_or(false),
        };
        if newer {
            best = Some(green.to_owned());
        }
    }
    let best = best?;
    let tracking = format!("refs/remotes/{remote}/{branch}");
    if let Ok(published) = revision(project_root, &tracking, deadline).await
        && (published == best
            || !is_ancestor(project_root, &published, &best, deadline)
                .await
                .unwrap_or(false))
    {
        return None;
    }
    Some(best)
}
