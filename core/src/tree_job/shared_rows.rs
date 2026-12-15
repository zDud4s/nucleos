//! The test groups a leaf declared (its handoff's `## Shared rows`), added to `nucleos.tests.yaml`
//! by the daemon in the branch worktree before the gate.
//!
//! The manifest is governed and outside every leaf's paths, so a leaf that adds files cannot claim
//! them itself, and the gate is red on unclaimed files. Each entry is a whole new group, as a fenced
//! yaml block. Only a group that is well formed, has a new name and claims nothing but existing files
//! inside the branch's declared paths is added, in alphabetical position among the existing groups
//! (so siblings' insertions land in different places). The result must pass
//! `tests_manifest_append::appends_only`, the same test the path fence widens by, and is committed
//! as the daemon. Nothing here ever fails the branch.

use std::path::Path;

use sqlx::SqlitePool;

use super::docs_paths::owns;
use super::model::Branch;
use super::report::parse_report;
use super::tests_manifest_append::{MANIFEST, appends_only};

/// What [`apply`] did: the names of the groups it added, and each entry it left alone with the reason.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Applied {
    pub claimed: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// A declared group: its name, the paths it claims, and its lines with the common indent removed.
struct Group {
    name: String,
    paths: Vec<String>,
    lines: Vec<String>,
}

/// Adds the groups of the handoff the branch's node recorded. Every problem is logged and
/// swallowed: a group that cannot be added must not stop the branch from being gated.
pub(super) async fn apply_for_branch(pool: &SqlitePool, branch: &Branch) {
    let (Some(worktree), Some(node_id)) = (&branch.worktree, &branch.node_id) else {
        return;
    };
    let handoff = match crate::work_nodes::get(pool, node_id).await {
        Ok(node) => node.handoff_path,
        Err(error) => {
            tracing::warn!(node = %node_id, %error, "could not read the node to find its shared rows");
            return;
        }
    };
    let Some(handoff) = handoff else {
        return;
    };
    let Ok(text) = tokio::fs::read_to_string(&handoff).await else {
        return;
    };
    let blocks = parse_report(&text).shared_rows;
    if blocks.is_empty() {
        return;
    }
    let applied = apply(Path::new(worktree), &branch.paths, &blocks).await;
    for (entry, reason) in &applied.skipped {
        tracing::warn!(branch = %branch.name, node = %node_id, entry = %first_line(entry), reason = %reason, "shared row skipped");
    }
    if !applied.claimed.is_empty() {
        tracing::info!(branch = %branch.name, node = %node_id, claimed = ?applied.claimed, "shared rows added to the tests manifest");
    }
}

fn first_line(block: &str) -> &str {
    block
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
}

/// Adds each group of `blocks` to the manifest in `worktree` and commits the result. Never fails;
/// refusals land in `skipped`.
pub(super) async fn apply(worktree: &Path, owned: &[String], blocks: &[String]) -> Applied {
    let mut applied = Applied::default();
    let file = worktree.join(MANIFEST);
    let Ok(original) = tokio::fs::read_to_string(&file).await else {
        skip_all(&mut applied, blocks, "the worktree has no tests manifest");
        return applied;
    };
    let root = worktree.to_string_lossy().into_owned();
    match super::driver::git(&root, &["status", "--porcelain", "--", MANIFEST]).await {
        Ok(status) if status.is_empty() => {}
        Ok(_) => {
            skip_all(
                &mut applied,
                blocks,
                "the tests manifest has uncommitted edits",
            );
            return applied;
        }
        Err(error) => {
            skip_all(&mut applied, blocks, &error);
            return applied;
        }
    }
    let known = existing_names(&original);
    let eol = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines: Vec<String> = original
        .lines()
        .map(|l| l.trim_end_matches('\r').to_owned())
        .collect();
    let mut added: Vec<String> = Vec::new();
    for block in blocks {
        let group = match parse_group(block) {
            Ok(group) => group,
            Err(reason) => {
                applied.skipped.push((block.clone(), reason));
                continue;
            }
        };
        if known.contains(&group.name) || added.contains(&group.name) {
            applied.skipped.push((
                block.clone(),
                format!("group `{}` already exists", group.name),
            ));
            continue;
        }
        if let Err(reason) = check_paths(worktree, owned, &group.paths) {
            applied.skipped.push((block.clone(), reason));
            continue;
        }
        if let Err(reason) = insert(&mut lines, &group) {
            applied.skipped.push((block.clone(), reason));
            continue;
        }
        added.push(group.name);
    }
    if added.is_empty() {
        return applied;
    }
    let mut text = lines.join(eol);
    if original.ends_with('\n') {
        text.push_str(eol);
    }
    if !appends_only(&original, &text) {
        let reason = "the result would not be a pure append of whole new groups";
        for block in blocks {
            if !applied.skipped.iter().any(|(entry, _)| entry == block) {
                applied.skipped.push((block.clone(), reason.to_owned()));
            }
        }
        return applied;
    }
    if let Err(error) = commit(&root, &file, &text, added.len()).await {
        let _ = tokio::fs::write(&file, &original).await;
        skip_all(&mut applied, blocks, &error);
        return applied;
    }
    applied.claimed = added;
    applied
}

fn skip_all(applied: &mut Applied, blocks: &[String], reason: &str) {
    for block in blocks {
        applied.skipped.push((block.clone(), reason.to_owned()));
    }
}

/// Writes `text` over the manifest and commits that one file as the daemon.
async fn commit(root: &str, file: &Path, text: &str, count: usize) -> Result<(), String> {
    tokio::fs::write(file, text)
        .await
        .map_err(|error| format!("could not write the tests manifest: {error}"))?;
    super::driver::git(root, &["add", "--", MANIFEST]).await?;
    let message = format!("Claim {count} test group(s) declared by the leaf");
    super::driver::git(
        root,
        &[
            "-c",
            "user.name=nucleos",
            "-c",
            "user.email=nucleos@localhost",
            "commit",
            "--no-verify",
            "-m",
            &message,
            "--",
            MANIFEST,
        ],
    )
    .await?;
    Ok(())
}

/// The group names under `tests.groups` of `manifest`; empty when it does not parse.
fn existing_names(manifest: &str) -> Vec<String> {
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(manifest) else {
        return Vec::new();
    };
    value
        .get("tests")
        .and_then(|tests| tests.get("groups"))
        .and_then(serde_yaml::Value::as_mapping)
        .map(|groups| {
            groups
                .keys()
                .filter_map(|key| key.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn significant(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#')
}

fn valid_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// A fenced block as a [`Group`], or why it is not one: exactly one key, a mapping with a `paths`
/// list of strings and a `reads` list of strings (every group in the manifest has one; an empty
/// list is accepted, a missing key is not), the key written as `name:` on the first line.
fn parse_group(block: &str) -> Result<Group, String> {
    if block.contains('\t') {
        return Err("tabs are not allowed".to_owned());
    }
    let raw: Vec<&str> = block.lines().map(|l| l.trim_end()).collect();
    let Some(base) = raw
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| indent(l))
        .min()
    else {
        return Err("empty block".to_owned());
    };
    let mut lines: Vec<String> = raw
        .iter()
        .map(|l| l.get(base..).unwrap_or("").to_owned())
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let value: serde_yaml::Value = serde_yaml::from_str(&lines.join("\n"))
        .map_err(|error| format!("malformed yaml: {error}"))?;
    let map = value.as_mapping().ok_or("not a mapping of one group")?;
    if map.len() != 1 {
        return Err("a block must hold exactly one group".to_owned());
    }
    let (key, body) = map.iter().next().ok_or("empty block")?;
    let name = key.as_str().ok_or("the group name is not a string")?;
    if !valid_name(name) {
        return Err(format!("`{name}` is not a valid group name"));
    }
    let header = format!("{name}:");
    let first = lines.iter().find(|l| significant(l)).map(|l| l.trim_end());
    if first != Some(header.as_str()) {
        return Err("the first line must be `<name>:`".to_owned());
    }
    let paths = body
        .get("paths")
        .and_then(serde_yaml::Value::as_sequence)
        .ok_or("the group has no `paths` list")?;
    let paths: Vec<String> = paths
        .iter()
        .map(|p| p.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or("`paths` holds a non-string")?;
    if paths.is_empty() {
        return Err("the group claims no path".to_owned());
    }
    // Every group in nucleos.tests.yaml declares `reads`, and the core test
    // `the_real_core_reads_cover_its_paths_and_the_root_files_its_tests_read` fails on one without.
    let reads = body
        .get("reads")
        .and_then(serde_yaml::Value::as_sequence)
        .ok_or("the group has no `reads` list")?;
    if reads.iter().any(|r| r.as_str().is_none()) {
        return Err("`reads` holds a non-string".to_owned());
    }
    Ok(Group {
        name: name.to_owned(),
        paths,
        lines,
    })
}

/// Every claimed path must be an existing file inside the branch's declared paths.
fn check_paths(worktree: &Path, owned: &[String], paths: &[String]) -> Result<(), String> {
    for raw in paths {
        let path = raw.replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        let bad = path.is_empty()
            || path.starts_with('/')
            || path.contains(':')
            || path.contains('*')
            || path
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == "..");
        if bad {
            return Err(format!("`{raw}` is not a plain relative file path"));
        }
        if !owned.iter().any(|glob| owns(glob, path)) {
            return Err(format!("`{raw}` is outside the branch's declared paths"));
        }
        if !worktree.join(path).is_file() {
            return Err(format!("`{raw}` is not an existing file"));
        }
    }
    Ok(())
}

/// Inserts `group` into the manifest `lines` at the groups' indentation: before the first existing
/// group whose name sorts after it (with the comments right above that group), else after the last.
fn insert(lines: &mut Vec<String>, group: &Group) -> Result<(), String> {
    let no_groups = || "the manifest has no `tests.groups` section".to_owned();
    let tests = lines
        .iter()
        .position(|l| l.trim_end() == "tests:")
        .ok_or_else(no_groups)?;
    let tests_child = lines[tests + 1..]
        .iter()
        .find(|l| significant(l))
        .map(|l| indent(l))
        .filter(|n| *n > 0)
        .ok_or_else(no_groups)?;
    let groups = (tests + 1..lines.len())
        .take_while(|i| !significant(&lines[*i]) || indent(&lines[*i]) > 0)
        .find(|i| indent(&lines[*i]) == tests_child && lines[*i].trim() == "groups:")
        .ok_or_else(no_groups)?;
    let Some(child) = lines[groups + 1..]
        .iter()
        .find(|l| significant(l))
        .map(|l| indent(l))
        .filter(|n| *n > tests_child)
    else {
        return Err(no_groups());
    };
    let mut at = None;
    let mut end = groups + 1;
    for (i, line) in lines.iter().enumerate().skip(groups + 1) {
        if !significant(line) {
            continue;
        }
        if indent(line) <= tests_child {
            break;
        }
        end = i + 1;
        if at.is_none()
            && indent(line) == child
            && let Some(name) = line.trim_end().strip_suffix(':')
            && valid_name(name.trim_start())
            && name.trim_start() > group.name.as_str()
        {
            at = Some(i);
        }
    }
    let mut at = at.unwrap_or(end);
    while at > groups + 1 && lines[at - 1].trim_start().starts_with('#') {
        at -= 1;
    }
    let pad = " ".repeat(child);
    let block: Vec<String> = group
        .lines
        .iter()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{pad}{l}")
            }
        })
        .collect();
    lines.splice(at..at, block);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const MANIFEST_TEXT: &str = "version: 1\ntests:\n  groups:\n    core:\n      paths: [core/]\n      command: bash a\n    shell:\n      paths: [shell/]\n  tools:\n    go: {}\n";

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A repo with the manifest, `core/src/x.rs`, `core/src/y.rs` and `shell/a.ts`, all committed.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "t@example.invalid"]);
        run_git(root, &["config", "user.name", "t"]);
        std::fs::create_dir_all(root.join("core/src")).unwrap();
        std::fs::create_dir_all(root.join("shell")).unwrap();
        std::fs::write(root.join(MANIFEST), MANIFEST_TEXT).unwrap();
        std::fs::write(root.join("core/src/x.rs"), "x").unwrap();
        std::fs::write(root.join("core/src/y.rs"), "y").unwrap();
        std::fs::write(root.join("shell/a.ts"), "a").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "init"]);
        dir
    }

    fn owned() -> Vec<String> {
        vec!["core/**".to_owned()]
    }

    fn manifest(root: &Path) -> String {
        std::fs::read_to_string(root.join(MANIFEST)).unwrap()
    }

    fn last_subject(root: &Path) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["log", "-1", "--format=%s"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[tokio::test]
    async fn a_new_group_goes_in_alphabetical_position_and_is_an_append() {
        let dir = repo();
        let root = dir.path();
        let block = "extra:\n  paths: [core/src/x.rs]\n  reads: [core/src/x.rs]\n  command: bash x"
            .to_owned();

        let applied = apply(root, &owned(), &[block]).await;

        assert_eq!(applied.claimed, vec!["extra"]);
        assert!(applied.skipped.is_empty(), "{:?}", applied.skipped);
        let after = manifest(root);
        assert_eq!(
            after,
            MANIFEST_TEXT.replace(
                "    shell:",
                "    extra:\n      paths: [core/src/x.rs]\n      reads: [core/src/x.rs]\n      command: bash x\n    shell:"
            )
        );
        assert!(appends_only(MANIFEST_TEXT, &after));
        assert_eq!(
            last_subject(root),
            "Claim 1 test group(s) declared by the leaf"
        );
    }

    #[tokio::test]
    async fn groups_sorting_last_go_to_the_end_and_an_indented_block_is_accepted() {
        let dir = repo();
        let root = dir.path();
        let blocks = vec![
            "    zeta:\n      paths: [core/src/y.rs]\n      reads: []".to_owned(),
            "  alpha:\n    paths:\n      - core/src/x.rs\n    reads:\n      - core/src/x.rs"
                .to_owned(),
        ];

        let applied = apply(root, &owned(), &blocks).await;

        assert_eq!(applied.claimed, vec!["zeta", "alpha"]);
        let after = manifest(root);
        assert_eq!(
            after,
            "version: 1\ntests:\n  groups:\n    alpha:\n      paths:\n        - core/src/x.rs\n      reads:\n        - core/src/x.rs\n    core:\n      paths: [core/]\n      command: bash a\n    shell:\n      paths: [shell/]\n    zeta:\n      paths: [core/src/y.rs]\n      reads: []\n  tools:\n    go: {}\n"
        );
        assert!(appends_only(MANIFEST_TEXT, &after));
        assert_eq!(
            last_subject(root),
            "Claim 2 test group(s) declared by the leaf"
        );
    }

    #[tokio::test]
    async fn an_existing_group_name_is_skipped_and_nothing_changes() {
        let dir = repo();
        let root = dir.path();
        let block = "core:\n  paths: [core/src/x.rs]\n  reads: []".to_owned();

        let applied = apply(root, &owned(), &[block]).await;

        assert!(applied.claimed.is_empty());
        assert!(
            applied.skipped[0].1.contains("already exists"),
            "{:?}",
            applied.skipped
        );
        assert_eq!(manifest(root), MANIFEST_TEXT);
        assert_eq!(last_subject(root), "init");
    }

    #[tokio::test]
    async fn a_path_outside_the_branch_or_a_missing_file_is_skipped() {
        let dir = repo();
        let root = dir.path();
        let blocks = vec![
            "outside:\n  paths: [shell/a.ts]\n  reads: []".to_owned(),
            "missing:\n  paths: [core/src/none.rs]\n  reads: []".to_owned(),
            "dir:\n  paths: [core/src]\n  reads: []".to_owned(),
            "glob:\n  paths: [core/src/**]\n  reads: []".to_owned(),
            "broken:\n  paths: [".to_owned(),
            "two:\n  paths: [core/src/x.rs]\n  reads: []\nthree:\n  paths: [core/src/y.rs]\n  reads: []"
                .to_owned(),
            "noreads:\n  paths: [core/src/x.rs]".to_owned(),
            "badreads:\n  paths: [core/src/x.rs]\n  reads: [[a]]".to_owned(),
        ];

        let applied = apply(root, &owned(), &blocks).await;

        assert!(applied.claimed.is_empty());
        assert_eq!(applied.skipped.len(), blocks.len(), "{:?}", applied.skipped);
        let reasons: Vec<&str> = applied.skipped.iter().map(|(_, r)| r.as_str()).collect();
        assert!(reasons[0].contains("outside"), "{reasons:?}");
        assert!(reasons[1].contains("not an existing file"), "{reasons:?}");
        assert!(reasons[2].contains("not an existing file"), "{reasons:?}");
        assert!(reasons[3].contains("plain relative"), "{reasons:?}");
        assert!(reasons[4].contains("malformed"), "{reasons:?}");
        assert!(reasons[5].contains("exactly one"), "{reasons:?}");
        assert!(reasons[6].contains("no `reads` list"), "{reasons:?}");
        assert!(
            reasons[7].contains("`reads` holds a non-string"),
            "{reasons:?}"
        );
        assert_eq!(manifest(root), MANIFEST_TEXT);
        assert_eq!(last_subject(root), "init");
    }

    #[tokio::test]
    async fn uncommitted_edits_to_the_manifest_stop_the_step() {
        let dir = repo();
        let root = dir.path();
        std::fs::write(root.join(MANIFEST), format!("{MANIFEST_TEXT}# note\n")).unwrap();

        let applied = apply(
            root,
            &owned(),
            &["extra:\n  paths: [core/src/x.rs]\n  reads: []".to_owned()],
        )
        .await;

        assert!(applied.claimed.is_empty());
        assert!(
            applied.skipped[0].1.contains("uncommitted"),
            "{:?}",
            applied.skipped
        );
    }
}
