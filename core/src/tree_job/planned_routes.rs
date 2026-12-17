//! The routes a tree's unmerged branches are going to add, and the file that tells a branch's gate
//! about them: `.nucleos-planned-routes.json` in the branch's worktree, read by the seam test.
//!
//! A branch is PLANNED while it is neither merged nor dropped, or while its start is pending. It
//! PRODUCES the routes its goal and prompt name that the feature branch does not serve yet, when it
//! owns a path under `core/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::model::Manifest;
use super::route_names;
use super::store;

/// The name of the file, at the root of a tree branch's worktree. Kept out of git by
/// `open::exclude_reports`.
pub(super) const FILE: &str = ".nucleos-planned-routes.json";

/// The key of `Branch.extra` that holds the routes the branch's start named.
pub(super) const NAMED_KEY: &str = "named_routes";

/// What is known of one planned branch.
#[derive(Debug, Default)]
pub(super) struct Planned {
    pub paths: Vec<String>,
    pub named: BTreeSet<String>,
}

fn strings(value: &Value) -> impl Iterator<Item = String> + '_ {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
}

/// PURE: the planned branches, by name.
pub(super) fn planned(manifest: &Manifest) -> BTreeMap<String, Planned> {
    let mut found = BTreeMap::new();
    for (name, branch) in &manifest.branches {
        if matches!(branch.state.as_str(), "merged" | "dropped") {
            continue;
        }
        let named = branch
            .extra
            .get(NAMED_KEY)
            .map(|held| strings(held).collect());
        found.insert(
            name.clone(),
            Planned {
                paths: branch.paths.clone(),
                named: named.unwrap_or_default(),
            },
        );
    }
    let pending = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object);
    for (name, record) in pending.into_iter().flatten() {
        if manifest
            .branches
            .get(name)
            .is_some_and(|branch| matches!(branch.state.as_str(), "merged" | "dropped"))
        {
            continue;
        }
        let entry: &mut Planned = found.entry(name.clone()).or_insert_with(|| Planned {
            paths: strings(&record["paths"]).collect(),
            named: BTreeSet::new(),
        });
        for text in [&record["goal"], &record["prompt"]] {
            entry
                .named
                .extend(route_names::named(text.as_str().unwrap_or_default()));
        }
    }
    found
}

/// Each planned producer and the routes it produces; a producer with none is left out.
pub(super) async fn producers(manifest: &Manifest) -> BTreeMap<String, BTreeSet<String>> {
    let root = &manifest.project_root;
    let feature = format!("refs/heads/{}", manifest.feature_branch);
    let exists = super::open::git(root, &["rev-parse", "--verify", "--quiet", &feature]).await;
    // Before the first branch opens there is no feature branch: the checkout is what it starts from.
    let revision: &str = if exists.is_ok() { &feature } else { "HEAD" };
    let mut served = BTreeMap::new();
    let mut found = BTreeMap::new();
    for (name, branch) in planned(manifest) {
        if !branch.paths.iter().any(|path| path.starts_with("core/")) {
            continue;
        }
        let mut routes = BTreeSet::new();
        for route in branch.named {
            if !served.contains_key(&route) {
                let answer = route_names::served(root, revision, &route).await;
                served.insert(route.clone(), answer);
            }
            if !served[&route] {
                routes.insert(route);
            }
        }
        if !routes.is_empty() {
            found.insert(name, routes);
        }
    }
    found
}

/// (Re)writes the file of `branch`'s worktree before its gate. Best effort: a gate without it only
/// judges the seam as strictly as before.
pub(super) async fn write(pool: &SqlitePool, job_id: &str, branch: &str, worktree: &str) {
    let result = match store::load(pool, job_id).await {
        Ok(Some(job)) => write_for(&job.manifest, branch, Path::new(worktree)).await,
        Ok(None) => Ok(()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = result {
        tracing::warn!(job = job_id, branch, %error, "could not write the planned routes");
    }
}

async fn write_for(manifest: &Manifest, branch: &str, worktree: &Path) -> Result<(), String> {
    // The main checkout is the owner's: nothing is written there.
    let root = Path::new(&manifest.project_root);
    match (worktree.canonicalize(), root.canonicalize()) {
        (Ok(here), Ok(main)) if here != main => {}
        _ => return Ok(()),
    }
    let routes: Vec<Value> = producers(manifest)
        .await
        .into_iter()
        .filter(|(producer, _)| producer != branch)
        .flat_map(|(producer, routes)| {
            routes
                .into_iter()
                .map(move |route| json!({"route": route, "branch": producer}))
        })
        .collect();
    let file = worktree.join(FILE);
    if routes.is_empty() {
        // Only a file of the daemon's own shape is removed.
        let ours = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|held| held["branch"].is_string() && held["routes"].is_array());
        if ours {
            std::fs::remove_file(&file).map_err(|error| error.to_string())?;
        }
        return Ok(());
    }
    // Excluded before the first write, also for a worktree opened before the file existed: the
    // checkpoint (`git add -A`) must never commit it.
    super::open::exclude_reports(&manifest.project_root).await?;
    let content = json!({"branch": branch, "routes": routes});
    std::fs::write(&file, content.to_string()).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::model::Branch;
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    fn branch(manifest: &mut Manifest, name: &str, path: &str, state: &str, routes: &[&str]) {
        let mut held = Branch::new(name, &[path.to_owned()], "code", None);
        held.state = state.to_owned();
        held.extra.insert(NAMED_KEY.to_owned(), json!(routes));
        manifest.branches.insert(name.to_owned(), held);
    }

    #[tokio::test]
    async fn the_file_holds_the_routes_of_unmerged_producers_and_goes_when_none_is_left() {
        let container = space_free_tempdir("planned-routes-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        let worktree = container.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let root = repo.to_string_lossy().into_owned();
        let mut manifest = Manifest::new("tree", "feat/x", "goal", &root, &[]);
        branch(&mut manifest, "api", "core/a/**", "building", &["/a/new"]);
        branch(&mut manifest, "done", "core/b/**", "merged", &["/b/merged"]);
        branch(&mut manifest, "ui", "shell/src/**", "building", &["/a/new"]);
        manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({"later": {"paths": ["core/c/**"], "goal": "", "prompt": "Add /c/{id}."}}),
        );

        write_for(&manifest, "ui", &worktree).await.unwrap();

        let held: Value =
            serde_json::from_slice(&std::fs::read(worktree.join(FILE)).unwrap()).unwrap();
        assert_eq!(
            held,
            json!({"branch": "ui", "routes": [
                {"route": "/a/new", "branch": "api"},
                {"route": "/c/{}", "branch": "later"},
            ]})
        );
        let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert!(exclude.lines().any(|line| line == format!("/{FILE}")));

        manifest.branches.get_mut("api").unwrap().state = "merged".to_owned();
        manifest.extra.remove("pending_starts");
        write_for(&manifest, "ui", &worktree).await.unwrap();
        assert!(!worktree.join(FILE).exists());

        manifest.branches.get_mut("api").unwrap().state = "building".to_owned();
        write_for(&manifest, "ui", &repo).await.unwrap();
        assert!(!repo.join(FILE).exists(), "never in the main checkout");
    }
}
