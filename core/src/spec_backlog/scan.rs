//! Discovery of spec files under `<state_dir>/specs/` and, until its removal is decided, a project's
//! legacy `.ai/specs/`. Specs are read-only inputs to the backlog, and `.ai/` is never written.

use std::fs;
use std::path::PathBuf;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::model::{Spec, SpecStatus};
use super::rekey::{LEGACY_SPECS_PREFIX, STATE_SPECS_PREFIX, rekey_legacy_specs};
use super::store::{StoreError, upsert_by_path};

/// Start of the reason a scan gives a spec whose file is gone; a spec carrying it is found again
/// when the file comes back, an owner's own abandon is not.
pub const GONE_REASON_PREFIX: &str = "spec file is gone: ";

pub struct ScanRoots {
    pub project_root: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
}

pub struct ScanReport {
    pub specs: Vec<Spec>,
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
}

#[derive(Debug)]
pub enum ScanError {
    Io(std::io::Error),
    Store(StoreError),
}

impl From<std::io::Error> for ScanError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<StoreError> for ScanError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<sqlx::Error> for ScanError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(StoreError::from(error))
    }
}

/// The hash a spec is keyed by: its bytes without the daemon-written `Estado:` line
/// ([`super::estado::hashed_view`]), so writing that line never makes the spec look edited.
pub fn content_sha(bytes: &[u8]) -> String {
    hex_sha(&super::estado::hashed_view(bytes))
}

fn hex_sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The file behind a stored path: `<state_dir>/specs/X` under the state dir, a legacy
/// `.ai/specs/X` (for reading only) under the project root. Any other path, or a missing root,
/// maps to `None`.
pub fn resolve_stored_path(roots: &ScanRoots, stored: &str) -> Option<PathBuf> {
    if let Some(path) = stored.strip_prefix(LEGACY_SPECS_PREFIX) {
        return roots
            .project_root
            .as_ref()
            .map(|root| root.join(".ai").join("specs").join(path));
    }
    stored.strip_prefix(STATE_SPECS_PREFIX).and_then(|path| {
        roots
            .state_dir
            .as_ref()
            .map(|root| root.join("specs").join(path))
    })
}

fn title(bytes: &[u8], fallback: &str) -> String {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("# ").map(str::to_owned))
        })
        .unwrap_or_else(|| fallback.to_owned())
}

pub async fn scan(
    pool: &SqlitePool,
    project_id: Option<&str>,
    roots: &ScanRoots,
) -> Result<ScanReport, ScanError> {
    // Ahead of discovery and of the abandon pass, so a moved spec keeps its row instead of being
    // abandoned under the old path and registered afresh under the new one.
    rekey_legacy_specs(pool, project_id, roots).await?;
    // The state dir first: a legacy file with a twin there is shadowed by it.
    let mut files = Vec::new();
    if let Some(root) = &roots.state_dir {
        files.push((root.join("specs"), STATE_SPECS_PREFIX.to_owned()));
    }
    if let Some(root) = &roots.project_root {
        let legacy = root.join(".ai").join("specs");
        files.push((legacy, LEGACY_SPECS_PREFIX.to_owned()));
    }
    let mut discovered: Vec<(String, PathBuf, String)> = Vec::new();
    let mut shadowed = std::collections::HashSet::new();
    // Prefixes whose directory was read, including empty directories: only specs under these can
    // be told to be gone.
    let mut read_prefixes: Vec<String> = Vec::new();
    for (directory, prefix) in files {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        read_prefixes.push(prefix.clone());
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let twin = format!("{STATE_SPECS_PREFIX}{name}");
            if prefix == LEGACY_SPECS_PREFIX && discovered.iter().any(|(s, _, _)| *s == twin) {
                shadowed.insert(format!("{prefix}{name}"));
                continue;
            }
            discovered.push((format!("{prefix}{name}"), path, name));
        }
    }
    discovered.sort_by(|left, right| left.0.cmp(&right.0));
    let mut report = ScanReport {
        specs: Vec::new(),
        new: 0,
        changed: 0,
        unchanged: 0,
    };
    let found: std::collections::HashSet<String> = discovered
        .iter()
        .map(|(stored, _, _)| stored.clone())
        .collect();
    for (stored_path, path, name) in discovered {
        let bytes = fs::read(&path);
        let bytes = bytes?;
        let sha = content_sha(&bytes);
        let mut previous =
            super::store::get_spec(pool, &super::model::spec_id(project_id, &stored_path)).await?;
        // A spec stored while the whole file was hashed is the same spec under the new hash.
        if let Some(old) = previous.as_mut()
            && old.content_sha != sha
            && old.content_sha == hex_sha(&bytes)
        {
            super::estado::rekey(pool, &old.id, &old.content_sha, &sha).await?;
            old.content_sha = sha.clone();
        }
        let spec = upsert_by_path(
            pool,
            project_id,
            &stored_path,
            &title(&bytes, name.trim_end_matches(".md")),
            &sha,
        )
        .await?;
        let spec = if spec.status == SpecStatus::Abandoned
            && spec
                .status_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with(GONE_REASON_PREFIX))
        {
            super::store::set_status(pool, &spec.id, SpecStatus::Discovered, None).await?;
            super::store::get_spec(pool, &spec.id)
                .await?
                .unwrap_or(spec)
        } else {
            spec
        };
        match previous {
            None => report.new += 1,
            Some(old) if old.content_sha == sha => report.unchanged += 1,
            Some(_) => {
                report.changed += 1;
                super::answered_in_spec::mark_pending(pool, &spec.id).await?;
            }
        }
        report.specs.push(spec);
    }
    if !read_prefixes.is_empty() {
        for spec in super::store::list_specs_by_project(pool, project_id).await? {
            let read = read_prefixes
                .iter()
                .any(|prefix| spec.path.starts_with(prefix.as_str()));
            if read
                && !found.contains(&spec.path)
                && !shadowed.contains(&spec.path)
                // A legacy row a re-key conflict left behind waits for its owner.
                && !spec
                    .path
                    .strip_prefix(LEGACY_SPECS_PREFIX)
                    .is_some_and(|name| found.contains(&format!("{STATE_SPECS_PREFIX}{name}")))
                && !matches!(spec.status, SpecStatus::Done | SpecStatus::Abandoned)
            {
                let reason = format!("{GONE_REASON_PREFIX}{}", spec.path);
                super::store::set_status(pool, &spec.id, SpecStatus::Abandoned, Some(&reason))
                    .await?;
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::{
        CriterionKind, CriterionStatus, NewCriterion, Spec, SpecKind, SpecStatus, spec_id,
    };
    use crate::spec_backlog::store::{get_spec, list_criteria, replace_criteria};
    use sha2::{Digest, Sha256};
    use sqlx::SqlitePool;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    const PROJECT: Option<&str> = Some("proj-1");

    fn sha_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let file = dir.join(name);
        fs::write(&file, bytes).unwrap();
        file
    }

    fn project_specs(root: &Path) -> PathBuf {
        root.join(".ai").join("specs")
    }

    fn state_specs(state: &Path) -> PathBuf {
        state.join("specs")
    }

    fn roots_at(project: &Path, state: &Path) -> ScanRoots {
        ScanRoots {
            project_root: Some(project.to_path_buf()),
            state_dir: Some(state.to_path_buf()),
        }
    }

    fn by_path<'a>(report: &'a ScanReport, path: &str) -> &'a Spec {
        report
            .specs
            .iter()
            .find(|spec| spec.path == path)
            .unwrap_or_else(|| panic!("{path} is not in the report"))
    }

    async fn stored(pool: &SqlitePool, id: &str) -> Spec {
        get_spec(pool, id).await.unwrap().expect("spec row")
    }

    async fn mark_extracted(pool: &SqlitePool, id: &str) {
        sqlx::query("UPDATE specs SET status = 'extracted' WHERE id = ?")
            .bind(id.to_owned())
            .execute(pool)
            .await
            .unwrap();
    }

    fn open_items(texts: &[&str]) -> Vec<NewCriterion> {
        texts
            .iter()
            .map(|text| NewCriterion {
                text: (*text).to_owned(),
                kind: CriterionKind::Behavior,
                verify_hint: None,
                status: CriterionStatus::Open,
            })
            .collect()
    }

    /// Sets the file read-only and returns the permissions to restore, so the tempdir can drop.
    fn set_read_only(file: &Path) -> fs::Permissions {
        let original = fs::metadata(file).unwrap().permissions();
        let mut read_only = original.clone();
        read_only.set_readonly(true);
        fs::set_permissions(file, read_only).unwrap();
        assert!(fs::metadata(file).unwrap().permissions().readonly());
        original
    }

    #[derive(Debug, PartialEq)]
    struct Snapshot {
        bytes: Vec<u8>,
        modified: SystemTime,
        read_only: bool,
        listing: Vec<String>,
    }

    fn snapshot(file: &Path) -> Snapshot {
        let metadata = fs::metadata(file).unwrap();
        let mut listing: Vec<String> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        listing.sort();
        Snapshot {
            bytes: fs::read(file).unwrap(),
            modified: metadata.modified().unwrap(),
            read_only: metadata.permissions().readonly(),
            listing,
        }
    }

    #[tokio::test]
    async fn scan_registers_md_files() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        // The `## ` line ahead of the title must not be taken for it.
        let alpha: &[u8] = b"Intro line\n## Not the title\n# Alpha title\nbody\n";
        let beta: &[u8] = b"No heading in this one\n";
        write_file(&state_specs(state.path()), "2026-01-01-alpha.md", alpha);
        write_file(&state_specs(state.path()), "2026-01-02-beta.md", beta);

        let report = scan(&pool, PROJECT, &roots_at(project.path(), state.path()))
            .await
            .unwrap();

        assert_eq!(report.new, 2);
        assert_eq!(report.changed, 0);
        assert_eq!(report.unchanged, 0);
        assert_eq!(report.specs.len(), 2);

        let alpha_path = "<state_dir>/specs/2026-01-01-alpha.md";
        let alpha_spec = by_path(&report, alpha_path);
        assert_eq!(alpha_spec.id, spec_id(PROJECT, alpha_path));
        assert_eq!(alpha_spec.project_id.as_deref(), PROJECT);
        assert_eq!(alpha_spec.title, "Alpha title");
        assert_eq!(alpha_spec.content_sha, sha_hex(alpha));
        assert_eq!(alpha_spec.kind, SpecKind::Unknown);
        assert_eq!(alpha_spec.status, SpecStatus::Discovered);

        let beta_path = "<state_dir>/specs/2026-01-02-beta.md";
        let beta_spec = by_path(&report, beta_path);
        assert_eq!(beta_spec.id, spec_id(PROJECT, beta_path));
        assert_eq!(beta_spec.title, "2026-01-02-beta");
        assert_eq!(beta_spec.content_sha, sha_hex(beta));
        assert_eq!(beta_spec.kind, SpecKind::Unknown);

        // The rows are really in the registry, not only in the report.
        assert_eq!(
            stored(&pool, &alpha_spec.id).await.content_sha,
            sha_hex(alpha)
        );
        assert_eq!(stored(&pool, &beta_spec.id).await.path, beta_path);

        assert_eq!(content_sha(alpha), sha_hex(alpha));
        assert_eq!(
            content_sha(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// A spec registered while the whole file was hashed (its `Estado:` line included) is found
    /// unchanged by the first scan that hashes it without the line: re-keyed, not re-discovered.
    #[tokio::test]
    async fn a_spec_hashed_with_its_estado_line_is_rekeyed_not_rediscovered() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let text: &[u8] = b"# Alpha\n**Estado:** aprovado\nbody\n";
        write_file(&state_specs(state.path()), "alpha.md", text);
        let spec = crate::spec_backlog::store::upsert_by_path(
            &pool,
            PROJECT,
            "<state_dir>/specs/alpha.md",
            "Alpha",
            &sha_hex(text),
        )
        .await
        .unwrap();
        mark_extracted(&pool, &spec.id).await;

        let report = scan(&pool, PROJECT, &roots_at(project.path(), state.path()))
            .await
            .unwrap();

        assert_eq!((report.new, report.changed, report.unchanged), (0, 0, 1));
        let after = stored(&pool, &spec.id).await;
        assert_eq!(after.status, SpecStatus::Extracted);
        assert_eq!(after.content_sha, content_sha(text));
        assert_ne!(after.content_sha, sha_hex(text));
    }

    // The owner's rule: a spec file is never altered, by anything in the backlog.
    #[tokio::test]
    async fn scan_never_opens_a_file_for_writing() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let alpha: &[u8] = b"# Alpha\nbody\n";
        let beta: &[u8] = b"# Beta\nbody\n";
        let alpha_file = write_file(&state_specs(state.path()), "alpha.md", alpha);
        let beta_file = write_file(&state_specs(state.path()), "beta.md", beta);
        let alpha_permissions = set_read_only(&alpha_file);
        let beta_permissions = set_read_only(&beta_file);
        let alpha_before = snapshot(&alpha_file);
        let beta_before = snapshot(&beta_file);
        let roots = roots_at(project.path(), state.path());

        let first = scan(&pool, PROJECT, &roots).await.unwrap();
        let second = scan(&pool, PROJECT, &roots).await.unwrap();

        assert_eq!(first.new, 2);
        assert_eq!(second.unchanged, 2);
        let alpha_id = spec_id(PROJECT, "<state_dir>/specs/alpha.md");
        let beta_id = spec_id(PROJECT, "<state_dir>/specs/beta.md");
        assert_eq!(stored(&pool, &alpha_id).await.content_sha, sha_hex(alpha));
        assert_eq!(stored(&pool, &beta_id).await.content_sha, sha_hex(beta));
        assert_eq!(snapshot(&alpha_file), alpha_before);
        assert_eq!(snapshot(&beta_file), beta_before);

        fs::set_permissions(&alpha_file, alpha_permissions).unwrap();
        fs::set_permissions(&beta_file, beta_permissions).unwrap();

        // The cut at the test module is what keeps these needles from matching themselves.
        let source = include_str!("scan.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for needle in [
            "OpenOptions",
            "File::create",
            "fs::write",
            "create_dir",
            "remove_file",
            "rename(",
            "set_permissions",
        ] {
            assert!(
                !production.contains(needle),
                "the scan's production code contains {needle}"
            );
        }
        // `fs::read(` and not `fs::read`, which `fs::read_dir` would satisfy on its own.
        assert!(
            production.contains("fs::read("),
            "the scan's production code never reads a file"
        );
    }

    #[tokio::test]
    async fn scan_ignores_non_markdown() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let specs = state_specs(state.path());
        write_file(&specs, "notes.txt", b"# Text\n");
        write_file(&specs, "old.md.bak", b"# Backup\n");
        write_file(&specs.join("sub"), "nested.md", b"# Nested\n");
        write_file(&specs.join("x.md"), "inner.md", b"# Inside a directory\n");
        write_file(&specs, "real.md", b"# Real\n");

        let report = scan(&pool, PROJECT, &roots_at(project.path(), state.path()))
            .await
            .unwrap();

        let paths: Vec<&str> = report.specs.iter().map(|spec| spec.path.as_str()).collect();
        assert_eq!(paths, vec!["<state_dir>/specs/real.md"]);
        assert_eq!(report.new, 1);
        let rows = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM specs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn rescan_with_new_sha_marks_stale() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let version_1: &[u8] = b"# Alpha\nfirst\n";
        let version_2: &[u8] = b"# Alpha\nsecond\n";
        let file = write_file(&state_specs(state.path()), "alpha.md", version_1);
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/alpha.md");
        replace_criteria(
            &pool,
            &id,
            &sha_hex(version_1),
            &open_items(&["one", "two"]),
        )
        .await
        .unwrap();
        mark_extracted(&pool, &id).await;

        fs::write(&file, version_2).unwrap();
        let report = scan(&pool, PROJECT, &roots).await.unwrap();

        assert_eq!(report.changed, 1);
        assert_eq!(report.new, 0);
        assert_eq!(report.unchanged, 0);
        let spec = stored(&pool, &id).await;
        assert_eq!(spec.status, SpecStatus::Discovered);
        assert_eq!(spec.content_sha, sha_hex(version_2));
        let criteria = list_criteria(&pool, &id).await.unwrap();
        assert_eq!(criteria.len(), 2);
        assert!(
            criteria
                .iter()
                .all(|criterion| criterion.status == CriterionStatus::Stale)
        );
    }

    #[tokio::test]
    async fn rescan_unchanged_keeps_status() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let bytes: &[u8] = b"# Alpha\nbody\n";
        write_file(&state_specs(state.path()), "alpha.md", bytes);
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/alpha.md");
        replace_criteria(&pool, &id, &sha_hex(bytes), &open_items(&["one"]))
            .await
            .unwrap();
        mark_extracted(&pool, &id).await;
        let criteria_before = list_criteria(&pool, &id).await.unwrap();

        let report = scan(&pool, PROJECT, &roots).await.unwrap();

        assert_eq!(report.unchanged, 1);
        assert_eq!(report.new, 0);
        assert_eq!(report.changed, 0);
        assert_eq!(stored(&pool, &id).await.status, SpecStatus::Extracted);
        assert_eq!(list_criteria(&pool, &id).await.unwrap(), criteria_before);
    }

    #[tokio::test]
    async fn missing_directories_are_an_empty_scan() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        // The state dir exists without `specs` under it.
        let state = tempfile::tempdir().unwrap();

        let cases = [
            ScanRoots {
                project_root: None,
                state_dir: None,
            },
            roots_at(project.path(), state.path()),
            roots_at(&project.path().join("nope"), &state.path().join("nope")),
        ];
        for roots in &cases {
            let report = scan(&pool, PROJECT, roots).await.unwrap();
            assert!(report.specs.is_empty());
            assert_eq!(report.new, 0);
            assert_eq!(report.changed, 0);
            assert_eq!(report.unchanged, 0);
        }
    }

    #[tokio::test]
    async fn non_utf8_file_is_registered() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let owned: Vec<u8> = vec![0xff, 0xfe, 0x00, 0x80, b'\n'];
        let bytes: &[u8] = &owned;
        assert!(String::from_utf8(owned.clone()).is_err());
        write_file(&state_specs(state.path()), "binary-ish.md", bytes);

        let report = scan(&pool, PROJECT, &roots_at(project.path(), state.path()))
            .await
            .unwrap();

        assert_eq!(report.new, 1);
        let spec = by_path(&report, "<state_dir>/specs/binary-ish.md");
        assert_eq!(spec.content_sha, sha_hex(bytes));
        assert_eq!(spec.title, "binary-ish");
    }

    #[test]
    fn resolve_stored_path_maps_both_roots() {
        let legacy_path = ".ai/specs/x.md";
        let state_path = "<state_dir>/specs/x.md";
        let state_file = Path::new("state").join("specs").join("x.md");

        let both = roots_at(Path::new("proj"), Path::new("state"));
        assert_eq!(
            resolve_stored_path(&both, state_path),
            Some(state_file.clone())
        );
        let legacy_file = Path::new("proj").join(".ai").join("specs").join("x.md");
        assert_eq!(
            resolve_stored_path(&both, legacy_path),
            Some(legacy_file.clone())
        );

        let no_project = ScanRoots {
            project_root: None,
            state_dir: Some(PathBuf::from("state")),
        };
        assert_eq!(
            resolve_stored_path(&no_project, state_path),
            Some(state_file)
        );

        let no_state = ScanRoots {
            project_root: Some(PathBuf::from("proj")),
            state_dir: None,
        };
        assert_eq!(resolve_stored_path(&no_state, state_path), None);
        assert_eq!(
            resolve_stored_path(&no_state, legacy_path),
            Some(legacy_file)
        );
        assert_eq!(resolve_stored_path(&no_project, legacy_path), None);
    }

    #[tokio::test]
    async fn a_deleted_spec_is_set_aside_and_says_why() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let file = write_file(&state_specs(state.path()), "gone.md", b"# Gone\n");
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/gone.md");

        fs::remove_file(file).unwrap();
        scan(&pool, PROJECT, &roots).await.unwrap();

        let spec = stored(&pool, &id).await;
        assert_eq!(spec.status, SpecStatus::Abandoned);
        assert!(
            spec.status_reason
                .as_deref()
                .unwrap_or_default()
                .contains(&spec.path)
        );
        assert_eq!(get_spec(&pool, &id).await.unwrap(), Some(spec));
    }

    #[tokio::test]
    async fn a_missing_specs_directory_abandons_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        write_file(&state_specs(state.path()), "a.md", b"# A\n");
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/a.md");
        mark_extracted(&pool, &id).await;

        fs::remove_dir_all(state_specs(state.path())).unwrap();
        scan(&pool, PROJECT, &roots).await.unwrap();

        let spec = stored(&pool, &id).await;
        assert_eq!(spec.status, SpecStatus::Extracted);
        assert_ne!(spec.status, SpecStatus::Abandoned);
    }

    #[tokio::test]
    async fn an_empty_specs_directory_still_means_the_spec_is_gone() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let file = write_file(&state_specs(state.path()), "a.md", b"# A\n");
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/a.md");

        fs::remove_file(file).unwrap();
        scan(&pool, PROJECT, &roots).await.unwrap();

        assert_eq!(stored(&pool, &id).await.status, SpecStatus::Abandoned);
    }

    #[tokio::test]
    async fn a_spec_that_comes_back_is_discovered_again() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let bytes = b"# Back\n";
        let file = write_file(&state_specs(state.path()), "back.md", bytes);
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/back.md");

        fs::remove_file(&file).unwrap();
        scan(&pool, PROJECT, &roots).await.unwrap();
        fs::write(&file, bytes).unwrap();
        scan(&pool, PROJECT, &roots).await.unwrap();

        assert_eq!(stored(&pool, &id).await.status, SpecStatus::Discovered);
    }

    #[tokio::test]
    async fn a_finished_spec_whose_file_is_gone_stays_done() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let file = write_file(&state_specs(state.path()), "done.md", b"# Done\n");
        let roots = roots_at(project.path(), state.path());
        scan(&pool, PROJECT, &roots).await.unwrap();
        let id = spec_id(PROJECT, "<state_dir>/specs/done.md");
        sqlx::query("UPDATE specs SET status = 'done' WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();

        fs::remove_file(file).unwrap();
        scan(&pool, PROJECT, &roots).await.unwrap();

        assert_eq!(stored(&pool, &id).await.status, SpecStatus::Done);
    }

    #[tokio::test]
    async fn a_scan_without_a_state_dir_leaves_state_dir_specs_alone() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        write_file(&state_specs(state.path()), "state.md", b"# State\n");
        scan(&pool, PROJECT, &roots_at(project.path(), state.path()))
            .await
            .unwrap();
        let state_id = spec_id(PROJECT, "<state_dir>/specs/state.md");
        mark_extracted(&pool, &state_id).await;

        let report = scan(
            &pool,
            PROJECT,
            &ScanRoots {
                project_root: Some(project.path().to_path_buf()),
                state_dir: None,
            },
        )
        .await
        .unwrap();

        assert!(report.specs.is_empty());
        assert_eq!(report.new, 0);
        assert_eq!(stored(&pool, &state_id).await.status, SpecStatus::Extracted);
    }

    #[tokio::test]
    async fn the_scan_reads_a_legacy_ai_specs_directory_without_writing_it() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let body: &[u8] = b"# Legacy\nEstado: por fazer\n";
        write_file(&project_specs(project.path()), "x.md", body);
        write_file(&project_specs(project.path()), "twin.md", b"# Old\n");
        write_file(&state_specs(state.path()), "twin.md", b"# New\n");

        let report = scan(&pool, PROJECT, &roots_at(project.path(), state.path()))
            .await
            .unwrap();

        let mut paths: Vec<&str> = report.specs.iter().map(|s| s.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, [".ai/specs/x.md", "<state_dir>/specs/twin.md"]);
        assert_eq!(
            fs::read(project_specs(project.path()).join("x.md")).unwrap(),
            body
        );
        let rows = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM specs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[tokio::test]
    async fn a_missing_spec_of_another_project_is_left_alone() {
        let pool = crate::testdb::fresh_pool().await;
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        let state_a = tempfile::tempdir().unwrap();
        let state_b = tempfile::tempdir().unwrap();
        write_file(&state_specs(state_b.path()), "other.md", b"# Other\n");
        scan(
            &pool,
            Some("project-b"),
            &roots_at(project_b.path(), state_b.path()),
        )
        .await
        .unwrap();
        let other = spec_id(Some("project-b"), "<state_dir>/specs/other.md");
        mark_extracted(&pool, &other).await;

        // Project a's specs directory is read and lacks `other.md`, under the same stored prefix.
        fs::create_dir_all(state_specs(state_a.path())).unwrap();
        scan(
            &pool,
            Some("project-a"),
            &roots_at(project_a.path(), state_a.path()),
        )
        .await
        .unwrap();

        assert_eq!(stored(&pool, &other).await.status, SpecStatus::Extracted);
    }
}
