//! Resources a fresh worktree shares with the project's checkout instead of owning.

use std::io;
use std::path::Path;

/// Links `<tree>/shell/node_modules` to the project's own, when the project has one and the tree
/// brings a `shell/` without it.
///
/// A resolution run's tree is born here and not through the Python tooling that links resources
/// for job trees, so without this `scripts/gates.sh shell` fails there with "shell/node_modules
/// missing". Best effort: a failure is logged and the tree stays usable. `unlink_links` removes
/// the link before any deletion, because git deletes THROUGH a junction on Windows.
pub(super) async fn link_shell_node_modules(project_root: &Path, tree: &Path) {
    let source = project_root.join("shell").join("node_modules");
    let link = tree.join("shell").join("node_modules");
    let tree_path = tree.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        if !source.is_dir() || !tree_path.join("shell").is_dir() {
            return Ok(());
        }
        // `symlink_metadata`: a dangling link still occupies the name.
        if std::fs::symlink_metadata(&link).is_ok() {
            return Ok(());
        }
        link_dir(&link, &source)
    })
    .await
    .unwrap_or_else(|error| Err(io::Error::other(error)));
    if let Err(error) = result {
        tracing::warn!(
            tree = %tree.display(),
            %error,
            "could not link shell/node_modules into the worktree"
        );
    }
}

/// A directory junction on Windows (no elevation needed) and a symlink elsewhere.
fn link_dir(link: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("mklink /J exited with {status}")))
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
}
