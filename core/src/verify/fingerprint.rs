//! The fingerprint of a verification unit: what makes a green result reusable.
//!
//! A unit's fingerprint folds together the map's version, the group's own entry, the values of the
//! environment variables the group declares, and the content of the files it reads. Two runs with
//! the same fingerprint would execute the same command over the same bytes, so the first's green
//! stands for the second.
//!
//! The machine's environment (system, architecture, tool versions, see [`environment`]) is folded
//! into the content hash, so a green never crosses to another platform or survives an upgrade. So
//! are the npm packages that are installed, which git ignores, and the gate scripts a unit runs.
//! Variables written as `NAME=val` in the command travel with the group's entry, which is hashed
//! whole.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::tests_map::{self, Group};

pub mod environment;
pub mod tree;

/// The fingerprint scheme; bumping it orphans every cached green, which is the point of a bump.
pub const SCHEME: &str = "fp3";

/// Listing a large tree is the slow part of a fingerprint, so it gets more room than the usual
/// git operation.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(60);

fn hex(hasher: Sha256) -> String {
    format!("{:x}", hasher.finalize())
}

/// Hex sha256 of the group's serialised entry: any edit to the map entry changes it.
pub fn entry_hash(group: &Group) -> String {
    // A `Group` always serialises; the fallback only keeps this infallible.
    let json = serde_json::to_string(group).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(json.as_bytes());
    hex(hasher)
}

/// The value of each named variable (`None` when unset), sorted by name so the order a map lists
/// them in never changes the fingerprint.
pub fn env_values(
    names: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, Option<String>)> {
    let mut values: Vec<(String, Option<String>)> = names
        .iter()
        .map(|name| (name.clone(), lookup(name)))
        .collect();
    values.sort_by(|a, b| a.0.cmp(&b.0));
    values
}

/// Folds the parts into `fp3:<hex>`. Every part is `\0`-terminated so two different splits of the
/// same bytes cannot collide, and an unset variable (`\x01unset`) differs from an empty one.
pub fn combine(
    map_version: u32,
    entry_hash: &str,
    env: &[(String, Option<String>)],
    content: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("map-version\0{map_version}\0entry\0{entry_hash}\0").as_bytes());
    for (name, value) in env {
        let value = value.as_deref().unwrap_or("\x01unset");
        hasher.update(format!("env\0{name}\0{value}\0").as_bytes());
    }
    hasher.update(format!("content\0{content}").as_bytes());
    format!("{SCHEME}:{}", hex(hasher))
}

/// Lets `std::io::copy` stream a file into the hasher without holding it in memory.
struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Hex sha256 over the listed files, relative to `worktree`. Blocking: it reads every file.
///
/// Each path is followed by a marker saying what it is, so a file that became a symlink or a
/// directory changes the hash: `-` missing, `l<target>` symlink, `d` directory or gitlink,
/// `f<size>` then the bytes for a file.
pub fn hash_files(worktree: &Path, paths: &[String]) -> Result<String, String> {
    let mut hasher = Sha256::new();
    for path in paths {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        let full = worktree.join(path);
        match std::fs::symlink_metadata(&full) {
            Err(_) => hasher.update(b"-"),
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&full)
                    .map(|target| target.to_string_lossy().into_owned())
                    .unwrap_or_default();
                hasher.update(b"l");
                hasher.update(target.as_bytes());
            }
            Ok(meta) if meta.is_dir() => hasher.update(b"d"),
            Ok(meta) => {
                hasher.update(format!("f{}", meta.len()).as_bytes());
                // A file that vanished since it was listed contributes only its size marker. One
                // that EXISTS but cannot be read (locked by an editor or a scanner) has no
                // fingerprint at all: hashing its size alone would give two same-length contents
                // the same key, and a cached green would be reused for the changed one.
                match std::fs::File::open(&full) {
                    Ok(mut file) => {
                        if let Err(error) = std::io::copy(&mut file, &mut HashWriter(&mut hasher)) {
                            return Err(format!("could not read {path}: {error}"));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("could not open {path}: {error}")),
                }
            }
        }
        hasher.update(b"\0");
    }
    Ok(hex(hasher))
}

/// A `reads` entry as a git pathspec: a glob stays a glob, anything else is a literal path with
/// its trailing `/` dropped so a directory names itself.
fn pathspec(read: &str) -> String {
    if read.contains('*') || read.contains('?') {
        format!(":(glob){read}")
    } else {
        format!(":(literal){}", read.trim_end_matches('/'))
    }
}

async fn list(
    worktree: &Path,
    flags: &[&str],
    pathspecs: &[String],
) -> Result<Vec<String>, String> {
    let mut args: Vec<OsString> = vec!["ls-files".into(), "-z".into()];
    args.extend(flags.iter().map(OsString::from));
    args.push("--".into());
    args.extend(pathspecs.iter().map(OsString::from));
    let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let result = crate::execution::git_exec::run_git(worktree, &refs, LIST_TIMEOUT).await?;
    if !result.succeeded() {
        return Err(format!(
            "git ls-files failed ({:?}): {}",
            result.exit_code, result.output_tail
        ));
    }
    Ok(result
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// The content hash of what a group reads: tracked and untracked-but-not-ignored files, plus
/// ignored ones when `include_ignored` and `reads` say so. Without `reads` it is the whole tree.
pub async fn content_hash(
    worktree: &Path,
    reads: Option<&[String]>,
    include_ignored: bool,
) -> Result<String, String> {
    let environment = environment::current(worktree).await?.identity();
    content_hash_with(worktree, reads, include_ignored, &environment).await
}

/// `content_hash` with the environment's identity given, so one request reads the tools once. It is
/// folded over the files' hash: another environment over the same bytes is another content.
pub async fn content_hash_with(
    worktree: &Path,
    reads: Option<&[String]>,
    include_ignored: bool,
    environment: &str,
) -> Result<String, String> {
    let pathspecs: Vec<String> = reads
        .map(|reads| reads.iter().map(|read| pathspec(read)).collect())
        .unwrap_or_default();
    let mut files = list(
        worktree,
        &["--cached", "--others", "--exclude-standard"],
        &pathspecs,
    )
    .await?;
    // Ignored files only count when the group names what to read: with no `reads` this would be
    // the whole build output (the map parser refuses that combination too).
    if include_ignored && reads.is_some() {
        files.extend(
            list(
                worktree,
                &["--others", "--ignored", "--exclude-standard"],
                &pathspecs,
            )
            .await?,
        );
    }
    if let Some(reads) = reads {
        // A pathspec is looser than the map's own matcher; refilter so both agree on what is read.
        files.retain(|path| reads.iter().any(|read| tests_map::matches(read, path)));
    }
    files.sort();
    files.dedup();
    let root = worktree.to_path_buf();
    let (files_hash, pins, packages) = tokio::task::spawn_blocking(move || {
        let files_hash = hash_files(&root, &files)?;
        let packages = hash_files(&root, &installed_packages(&files))?;
        Ok::<_, String>((files_hash, toolchain_pins(&root), packages))
    })
    .await
    .map_err(|error| format!("hashing the files panicked: {error}"))??;
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "environment\0{environment}\0pins\0{pins}\0packages\0{packages}\0files\0{files_hash}"
        )
        .as_bytes(),
    );
    Ok(hex(hasher))
}

/// npm's own record of what is installed, beside each lockfile the group reads. `node_modules` is
/// ignored by git and is often a link to the main checkout's, so the lockfile alone does not say
/// which packages a run would use.
fn installed_packages(files: &[String]) -> Vec<String> {
    files
        .iter()
        .filter_map(|path| path.strip_suffix("package-lock.json"))
        .filter(|dir| dir.is_empty() || dir.ends_with('/'))
        .map(|dir| format!("{dir}node_modules/.package-lock.json"))
        .collect()
}

/// `content` with the gate scripts that `argv` runs, when it runs one of the map's
/// `gate_entrypoints`. A branch's unit may run the project root's copy instead of its own
/// (`gate_crates`), and a group need not list the script in `reads`, so both copies count.
pub async fn with_gate_scripts(
    content: String,
    worktree: &Path,
    project_root: Option<&Path>,
    entrypoints: &[String],
    argv: &[String],
) -> Result<String, String> {
    let runs_one = argv.iter().any(|word| {
        let word = word.replace('\\', "/");
        entrypoints.iter().any(|entry| {
            word.strip_suffix(entry.as_str())
                .is_some_and(|before| before.is_empty() || before.ends_with('/'))
        })
    });
    if !runs_one {
        return Ok(content);
    }
    let worktree = worktree.to_path_buf();
    let project_root = project_root.map(Path::to_path_buf);
    let entrypoints = entrypoints.to_vec();
    let (own, root) = tokio::task::spawn_blocking(move || {
        let own = hash_files(&worktree, &entrypoints)?;
        let root = project_root
            .map(|root| hash_files(&root, &entrypoints))
            .transpose()?;
        Ok::<_, String>((own, root.unwrap_or_else(|| "-".to_string())))
    })
    .await
    .map_err(|error| format!("hashing the gate scripts panicked: {error}"))??;
    let mut hasher = Sha256::new();
    hasher.update(format!("gate-scripts\0{own}\0{root}\0content\0{content}").as_bytes());
    Ok(hex(hasher))
}

/// The files at the root of a project that choose a tool's version.
const PIN_FILES: [&str; 6] = [
    "rust-toolchain.toml",
    "rust-toolchain",
    ".nvmrc",
    ".node-version",
    ".python-version",
    ".tool-versions",
];

/// Hex sha256 over the worktree's own [`PIN_FILES`]: the tools are read in the daemon's cwd, so a
/// worktree that pins another version would otherwise share a fingerprint with one that does not.
/// A missing file is a stable empty marker, an unreadable one another, so neither is an omission.
fn toolchain_pins(worktree: &Path) -> String {
    let mut hasher = Sha256::new();
    for name in PIN_FILES {
        hasher.update(name.as_bytes());
        match std::fs::read(worktree.join(name)) {
            Ok(bytes) => {
                hasher.update(b"\0f");
                hasher.update(&bytes);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => hasher.update(b"\0-"),
            Err(_) => hasher.update(b"\0?"),
        }
        hasher.update(b"\0");
    }
    hex(hasher)
}

/// The group's fingerprint from an already computed content hash; the environment comes from the
/// daemon's own process.
pub fn group_fingerprint_from(map_version: u32, group: &Group, content: &str) -> String {
    combine(
        map_version,
        &entry_hash(group),
        &env_values(&group.env, |name| std::env::var(name).ok()),
        content,
    )
}

pub async fn group_fingerprint(
    worktree: &Path,
    map_version: u32,
    group: &Group,
) -> Result<String, String> {
    let content = content_hash(worktree, group.reads.as_deref(), group.include_ignored).await?;
    Ok(group_fingerprint_from(map_version, group, &content))
}

/// The fingerprint of the project's `gate_command` unit, which has no map entry: the command text
/// and the content of the whole tree.
pub fn gate_fingerprint_from(command: &str, content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("gate\0{command}\0content\0{content}").as_bytes());
    format!("{SCHEME}:{}", hex(hasher))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// A file held open with no sharing (an editor, a scanner) cannot be read; it must make the
    /// hash fail rather than fall back to a size-only fingerprint.
    #[cfg(windows)]
    #[test]
    fn hash_files_errors_on_an_unreadable_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "one").unwrap();
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(dir.path().join("a.rs"))
            .unwrap();
        let result = hash_files(dir.path(), &["a.rs".to_string()]);
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn hash_files_still_hashes_readable_and_vanished_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "one").unwrap();
        let both = hash_files(dir.path(), &["a.rs".to_string(), "gone.rs".to_string()]).unwrap();
        std::fs::write(dir.path().join("a.rs"), "two").unwrap();
        let changed = hash_files(dir.path(), &["a.rs".to_string(), "gone.rs".to_string()]).unwrap();
        assert_ne!(both, changed);
    }

    fn group() -> Group {
        Group {
            paths: vec!["core/".into()],
            check: None,
            command: "run-tests core".into(),
            select: None,
            reads: None,
            cache: true,
            env: Vec::new(),
            include_ignored: false,
            filters: Vec::new(),
            sweep: true,
            scanners: Vec::new(),
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let full = dir.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }

    /// A committed repo with `core/a.rs`, `docs/b.md` and `ignored/x.txt` (ignored by git).
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        write(dir.path(), ".gitignore", "ignored/\n");
        write(dir.path(), "core/a.rs", "fn a() {}\n");
        write(dir.path(), "docs/b.md", "# b\n");
        write(dir.path(), "ignored/x.txt", "x1\n");
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    fn reads(paths: &[&str]) -> Option<Vec<String>> {
        Some(paths.iter().map(|path| (*path).to_string()).collect())
    }

    #[test]
    fn entry_hash_is_stable_for_the_same_group() {
        assert_eq!(entry_hash(&group()), entry_hash(&group()));
        assert_eq!(entry_hash(&group()).len(), 64);
    }

    #[test]
    fn entry_hash_changes_with_each_field() {
        let variants = [
            Group {
                paths: vec!["shell/".into()],
                ..group()
            },
            Group {
                check: Some("run-check".into()),
                ..group()
            },
            Group {
                command: "run-tests all".into(),
                ..group()
            },
            Group {
                select: Some("select.py".into()),
                ..group()
            },
            Group {
                reads: reads(&["core/"]),
                ..group()
            },
            Group {
                cache: false,
                ..group()
            },
            Group {
                env: vec!["FOO".into()],
                ..group()
            },
            Group {
                include_ignored: true,
                ..group()
            },
        ];
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(entry_hash(&group()));
        for variant in &variants {
            assert!(
                seen.insert(entry_hash(variant)),
                "a field did not move the hash: {variant:?}"
            );
        }
    }

    #[test]
    fn combine_changes_with_the_map_version_and_an_env_value() {
        let env = vec![("A".to_string(), Some("1".to_string()))];
        let base = combine(1, "e", &env, "c");
        assert_eq!(base, combine(1, "e", &env, "c"));
        assert_ne!(base, combine(2, "e", &env, "c"));
        assert_ne!(base, combine(1, "other", &env, "c"));
        assert_ne!(base, combine(1, "e", &env, "other"));
        let changed = vec![("A".to_string(), Some("2".to_string()))];
        assert_ne!(base, combine(1, "e", &changed, "c"));
        // Unset differs from set-but-empty.
        let unset = vec![("A".to_string(), None)];
        let empty = vec![("A".to_string(), Some(String::new()))];
        assert_ne!(combine(1, "e", &unset, "c"), combine(1, "e", &empty, "c"));
    }

    #[test]
    fn env_values_reports_set_and_unset_names_sorted() {
        let names = vec!["B".to_string(), "A".to_string(), "C".to_string()];
        let values = env_values(&names, |name| (name != "B").then(|| format!("v{name}")));
        assert_eq!(
            values,
            vec![
                ("A".to_string(), Some("vA".to_string())),
                ("B".to_string(), None),
                ("C".to_string(), Some("vC".to_string())),
            ]
        );
    }

    #[test]
    fn the_fingerprint_carries_the_scheme_prefix() {
        let combined = combine(1, "e", &[], "c");
        let hex = combined.strip_prefix("fp3:").expect("fp3 prefix");
        assert_eq!(hex.len(), 64);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(group_fingerprint_from(1, &group(), "c").starts_with("fp3:"));
        assert!(gate_fingerprint_from("make", "c").starts_with("fp3:"));
        assert_eq!(SCHEME, "fp3");
    }

    /// The real `core` group out of the repository's own map: the test is about what that entry
    /// reads, so it must not be a copy that could drift.
    fn real_core_group() -> Group {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the repository root");
        match tests_map::load(root) {
            tests_map::MapState::Valid(map) => map
                .tests
                .groups
                .get("core")
                .expect("a `core` group")
                .clone(),
            other => panic!("{}: {other:?}", tests_map::MAP_FILE),
        }
    }

    #[tokio::test]
    async fn core_reads_ignore_docs_and_shell_but_not_core() {
        let dir = repo();
        write(dir.path(), "shell/src/app.ts", "export {};\n");
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "shell"]);
        let g = real_core_group();
        let before = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        write(dir.path(), "docs/b.md", "# b, edited\n");
        write(dir.path(), "docs/new.md", "untracked docs\n");
        write(dir.path(), "shell/src/app.ts", "export const x = 1;\n");
        write(dir.path(), "shell/src/new.ts", "untracked shell\n");
        let after_outside = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_eq!(
            before, after_outside,
            "docs/ or shell/ moved the core fingerprint"
        );
        write(dir.path(), "core/a.rs", "fn a() { changed(); }\n");
        let after_core = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_ne!(before, after_core);
    }

    #[tokio::test]
    async fn the_environment_moves_the_group_and_the_gate_fingerprint() {
        use environment::{Tool, fixed};
        let dir = repo();
        let mut seen = HashSet::new();
        let another_host = "rustc 1.97.1 (8bab26f4f 2026-07-14)\nhost: x86_64-unknown-linux-gnu";
        for env in [
            fixed::sample(),
            // The same first line, another host.
            fixed::with("rustc", Tool::Version(another_host.into())),
            fixed::with("node", Tool::Version("v27.0.0".into())),
            fixed::with("node", Tool::Absent),
        ] {
            fixed::set(dir.path(), env);
            let group_key = group_fingerprint(dir.path(), 1, &group()).await.unwrap();
            assert_eq!(
                group_key,
                group_fingerprint(dir.path(), 1, &group()).await.unwrap()
            );
            let content = content_hash(dir.path(), None, false).await.unwrap();
            assert!(seen.insert(group_key));
            assert!(seen.insert(gate_fingerprint_from("make", &content)));
        }
    }

    #[tokio::test]
    async fn a_node_version_file_moves_the_content_hash() {
        let dir = repo();
        let reads = reads(&["core/"]);
        let before = content_hash(dir.path(), reads.as_deref(), false).await;
        write(dir.path(), ".nvmrc", "27\n");
        let after = content_hash(dir.path(), reads.as_deref(), false).await;
        assert_ne!(before.unwrap(), after.unwrap());
    }

    #[tokio::test]
    async fn installed_npm_packages_move_only_a_group_that_reads_the_lockfile() {
        let dir = repo();
        write(dir.path(), ".gitignore", "node_modules/\n");
        write(dir.path(), "shell/package-lock.json", "{}\n");
        let shell = reads(&["shell/"]);
        let core = reads(&["core/"]);
        let shell_before = content_hash(dir.path(), shell.as_deref(), false).await;
        let core_before = content_hash(dir.path(), core.as_deref(), false).await;
        write(
            dir.path(),
            "shell/node_modules/.package-lock.json",
            "{\"packages\":{}}\n",
        );
        let shell_after = content_hash(dir.path(), shell.as_deref(), false).await;
        let core_after = content_hash(dir.path(), core.as_deref(), false).await;
        assert_ne!(shell_before.unwrap(), shell_after.unwrap());
        assert_eq!(core_before.unwrap(), core_after.unwrap());
    }

    #[tokio::test]
    async fn a_gate_script_moves_only_the_units_that_run_it() {
        let worktree = repo();
        let root = repo();
        let entrypoints = vec!["scripts/gates.sh".to_string()];
        let key = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|word| (*word).to_string()).collect();
            let (worktree, root) = (worktree.path().to_path_buf(), root.path().to_path_buf());
            let entrypoints = entrypoints.clone();
            async move {
                with_gate_scripts("c".into(), &worktree, Some(&root), &entrypoints, &argv)
                    .await
                    .unwrap()
            }
        };
        let gate = ["bash", "scripts/gates.sh", "sidecars"];
        let before = key(&gate).await;
        assert_eq!(key(&["python", "x.py"]).await, "c");
        assert_eq!(key(&["bash", "other-scripts/gates.sh"]).await, "c");
        write(worktree.path(), "scripts/gates.sh", "echo 1\n");
        let own = key(&gate).await;
        assert_ne!(before, own, "the worktree's copy");
        write(root.path(), "scripts/gates.sh", "echo 2\n");
        assert_ne!(own, key(&gate).await, "the root's copy");
        assert_eq!(key(&["python", "x.py"]).await, "c");
    }

    #[tokio::test]
    async fn a_worktree_toolchain_pin_moves_the_content_hash() {
        let one = repo();
        let two = repo();
        let reads = reads(&["core/"]);
        let hash = |dir: &tempfile::TempDir| {
            let path = dir.path().to_path_buf();
            let reads = reads.clone();
            async move {
                content_hash_with(&path, reads.as_deref(), false, "rustc 1.90.0\ncargo 1.90.0")
                    .await
                    .unwrap()
            }
        };
        assert_eq!(hash(&one).await, hash(&two).await);
        // The pin is untracked and outside `reads`: only the pin fold can tell the two apart.
        write(
            one.path(),
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.90.0\"\n",
        );
        write(
            two.path(),
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.91.0\"\n",
        );
        assert_ne!(hash(&one).await, hash(&two).await);
    }

    #[tokio::test]
    async fn a_change_inside_reads_moves_the_fingerprint() {
        let dir = repo();
        let g = Group {
            reads: reads(&["core/"]),
            ..group()
        };
        let before = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_eq!(before, group_fingerprint(dir.path(), 1, &g).await.unwrap());
        write(dir.path(), "core/a.rs", "fn a() { changed(); }\n");
        let after = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn a_change_outside_reads_keeps_it() {
        let dir = repo();
        let g = Group {
            reads: reads(&["core/"]),
            ..group()
        };
        let before = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        write(dir.path(), "docs/b.md", "# b, edited\n");
        write(dir.path(), "docs/new.md", "untracked and outside\n");
        let after = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn without_reads_an_untracked_file_moves_it() {
        let dir = repo();
        let g = group();
        let before = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        write(dir.path(), "docs/new.md", "untracked\n");
        let after = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn a_deleted_tracked_file_moves_it() {
        let dir = repo();
        let g = Group {
            reads: reads(&["core/"]),
            ..group()
        };
        let before = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        std::fs::remove_file(dir.path().join("core/a.rs")).unwrap();
        let after = group_fingerprint(dir.path(), 1, &g).await.unwrap();
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn an_ignored_file_moves_it_only_with_include_ignored() {
        let dir = repo();
        let plain = Group {
            reads: reads(&["core/", "ignored/"]),
            ..group()
        };
        let inclusive = Group {
            include_ignored: true,
            ..plain.clone()
        };
        let plain_before = group_fingerprint(dir.path(), 1, &plain).await.unwrap();
        let inclusive_before = group_fingerprint(dir.path(), 1, &inclusive).await.unwrap();
        write(dir.path(), "ignored/x.txt", "x2, changed\n");
        let plain_after = group_fingerprint(dir.path(), 1, &plain).await.unwrap();
        let inclusive_after = group_fingerprint(dir.path(), 1, &inclusive).await.unwrap();
        assert_eq!(plain_before, plain_after);
        assert_ne!(inclusive_before, inclusive_after);
    }

    #[test]
    fn gate_fingerprint_changes_with_the_command() {
        let base = gate_fingerprint_from("make test", "c");
        assert_eq!(base, gate_fingerprint_from("make test", "c"));
        assert_ne!(base, gate_fingerprint_from("make check", "c"));
        assert_ne!(base, gate_fingerprint_from("make test", "other"));
    }
}
