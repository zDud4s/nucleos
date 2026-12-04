//! The wider area a conversation may work in: its root, the other checkouts of the same repository,
//! and the system temp directory.
//!
//! **Only a conversation gets it, and only for the length of one call.** An unattended run is
//! confined to its own worktree on purpose, so nothing here is on unless `within` is wrapped
//! around the call. A rooted turn is the owner working across the project's worktrees and `$TEMP`.
//!
//! The comparison stays lexical: these are more roots for the same `normalize_path` +
//! `fold_for_containment` test.

use super::*;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// The roots besides the workspace, and the temp directory, both normalised and folded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Area {
    roots: Vec<String>,
    temp: Option<String>,
    /// Where the daemon keeps its worktrees: `<root>/.nucleos/worktrees` per root, plus
    /// `NUCLEOS_WORKTREE_ROOT` when set. See `daemon_tree`.
    daemon: Vec<String>,
}

fn fold(path: &Path) -> String {
    fold_for_containment(&normalize_path(&path.to_string_lossy(), None))
}

/// `<root>/.nucleos/worktrees` (the default `worktree::worktree_root`) for a normalised, folded root.
fn daemon_root_of(root: &str) -> String {
    fold_for_containment(&format!(
        "{root}/{}/worktrees",
        crate::execution::worktree::ARTIFACTS_DIR
    ))
}

impl Area {
    pub fn new(roots: &[PathBuf], temp: Option<&Path>) -> Self {
        let roots: Vec<String> = roots.iter().map(|root| fold(root)).collect();
        Self {
            daemon: roots.iter().map(|root| daemon_root_of(root)).collect(),
            roots,
            temp: temp.map(fold),
        }
    }

    /// Adds the configured `NUCLEOS_WORKTREE_ROOT` as a daemon worktree location.
    pub fn with_daemon_root(mut self, root: Option<&Path>) -> Self {
        self.daemon.extend(root.map(fold));
        self
    }
}

impl Area {
    /// The same area with more roots, for rebuilding checkouts the disk no longer holds.
    #[cfg(any(test, feature = "testkit"))]
    pub fn with_roots(mut self, roots: &[PathBuf]) -> Self {
        let more = Self::new(roots, None);
        self.roots.extend(more.roots);
        self.daemon.extend(more.daemon);
        self
    }
}

// The initializer IS `const`; clippy 1.97 still reports it inside the macro.
#[allow(clippy::missing_const_for_thread_local)]
mod active {
    use super::Area;
    use std::cell::RefCell;
    thread_local! {
        pub(super) static ACTIVE: RefCell<Option<Area>> = const { RefCell::new(None) };
    }
}
use active::ACTIVE;

/// Runs `f` with `area` counted as inside the run. Restored afterwards, also on a panic, so a
/// conversation's area can never leak into the next call this thread classifies.
pub fn within<T>(area: &Area, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Area>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            ACTIVE.with(|active| *active.borrow_mut() = previous);
        }
    }
    let _restore = Restore(ACTIVE.with(|active| active.replace(Some(area.clone()))));
    f()
}

fn under(path: &str, root: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

/// PURE but for the active area: whether a resolved, folded path lies in the workspace or, inside
/// `within`, in one of the area's roots or the temp directory — and, inside `within`, not in one
/// of the daemon's own worktrees (`daemon_tree`).
pub(super) fn inside(resolved: &str, workspace: &str) -> bool {
    ACTIVE.with(|active| {
        let active = active.borrow();
        let Some(area) = active.as_ref() else {
            return under(resolved, workspace);
        };
        !daemon_tree(resolved, workspace, area)
            && (under(resolved, workspace)
                || area.roots.iter().any(|root| under(resolved, root))
                || area
                    .temp
                    .as_deref()
                    .is_some_and(|temp| under(resolved, temp)))
    })
}

/// Whether a conversation's path lies in a tree the daemon is working in: under a daemon worktree
/// root (`Area::daemon`, and the workspace's own `.nucleos/worktrees`) and not in a checkout of the
/// conversation that itself lies there.
///
/// Dropping those trees from the checkout list (`daemon_worktree`) is not enough: they default to
/// `<project>/.nucleos/worktrees/`, INSIDE the main checkout, a root of every chat's area, so
/// `run-*`, `job-*`, `integration-*` and `postgate-*` would be writable by any chat. A
/// conversation rooted in one of those trees keeps it, and so does a human's sibling checkout under
/// a shared `NUCLEOS_WORKTREE_ROOT`. An unattended run has no area and is unaffected.
fn daemon_tree(resolved: &str, workspace: &str, area: &Area) -> bool {
    let own = daemon_root_of(workspace);
    area.daemon
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(own.as_str()))
        .filter(|daemon| under(resolved, daemon))
        .any(|daemon| {
            !std::iter::once(workspace)
                .chain(area.roots.iter().map(String::as_str))
                .any(|base| base != daemon && under(base, daemon) && under(resolved, base))
        })
}

/// The temp directory a path names through the shell, spelled out, when an area is active:
/// `$TEMP/x`, `${TMP}/x`, `$TMPDIR/x`, `$env:TEMP\x`, `%TEMP%\x`, and Git bash's `/tmp/x`.
/// `None` for anything else, which keeps its old reading: a `$` the shell rewrites is outside.
pub(super) fn expand_temp(
    candidate: &str,
    shell: Option<crate::command_reader::Shell>,
) -> Option<String> {
    let temp = ACTIVE.with(|active| active.borrow().as_ref().and_then(|area| area.temp.clone()))?;
    let lowered = candidate.to_ascii_lowercase();
    let spellings = [
        "$temp",
        "${temp}",
        "$tmp",
        "${tmp}",
        "$tmpdir",
        "${tmpdir}",
        "$env:temp",
        "$env:tmp",
        "%temp%",
        "%tmp%",
    ];
    let rest = spellings
        .iter()
        .find_map(|spelling| {
            lowered
                .strip_prefix(spelling)
                .filter(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
                .map(|rest| &candidate[candidate.len() - rest.len()..])
        })
        .or_else(|| {
            (shell == Some(crate::command_reader::Shell::Posix))
                .then(|| lowered.strip_prefix("/tmp"))
                .flatten()
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                .map(|rest| &candidate[candidate.len() - rest.len()..])
        })?;
    // Anything the shell would still rewrite past the prefix is not a place this can name.
    if rest.contains(['$', '%', '~']) {
        return None;
    }
    Some(format!("{temp}{}", rest.replace('\\', "/")))
}

/// Whether an area is active on this thread, that is, whether the call runs inside `within`.
///
/// The POSIX reader (`command_reader::parse`) spells assigned literals out for every line; whether
/// that spelling may be USED is this question: only inside a conversation's call, as for `inside`.
pub(super) fn active() -> bool {
    ACTIVE.with(|active| active.borrow().is_some())
}

/// A PowerShell line with the variables it assigned itself spelled out, when an area is active and
/// the line has any: `$S = "<scratchpad>"; Get-Content $S\gate.log` is read as the path it is.
/// `None` leaves the line as it was.
///
/// POSIX lines are NOT spelled here: `command_reader::parse` knows an assignment's scope (subshell,
/// branch, loop, pipeline), which this lexical pass cannot (`SimpleCommand::spelled`). This pass is
/// for PowerShell, whose grammar the parser does not yet read.
///
/// Only a segment that is nothing but one literal assignment (`$NAME = value`) counts, and only for
/// later segments. A value holding `$`, a backtick or `(` is not literal and is not recorded.
/// Lexical: an assignment in a branch that did not run is spelled out anyway, and the result is
/// still checked like any other path.
pub(super) fn spelled_out_powershell(command: &str) -> Option<String> {
    use crate::command_reader::Shell;
    if !active() || !command.contains('$') {
        return None;
    }
    let base = command.as_ptr() as usize;
    let mut assigned: Vec<(String, String)> = Vec::new();
    let mut out = String::with_capacity(command.len());
    let mut copied = 0;
    for segment in crate::command_reader::segments(command, Shell::PowerShell) {
        let start = (segment.as_ptr() as usize).wrapping_sub(base);
        if start < copied || start + segment.len() > command.len() {
            return None;
        }
        out.push_str(&command[copied..start]);
        out.push_str(&substitute(segment, &assigned));
        copied = start + segment.len();
        if let Some((name, value)) = literal_assignment(segment) {
            assigned.retain(|(known, _)| !known.eq_ignore_ascii_case(&name));
            assigned.push((name, value));
        }
    }
    out.push_str(&command[copied..]);
    (out != command).then_some(out)
}

fn literal_assignment(segment: &str) -> Option<(String, String)> {
    let words = shell_words(segment);
    let (name, value) = match words.as_slice() {
        [name, equals, value] if equals == "=" => (name.strip_prefix('$')?, value.as_str()),
        [word] => {
            let (name, value) = word.split_once('=')?;
            (name.strip_prefix('$')?, value)
        }
        _ => return None,
    };
    let identifier = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (identifier && !value.is_empty() && !value.contains(['$', '`', '(']))
        .then(|| (name.to_owned(), value.to_owned()))
}

/// `$NAME` and `${NAME}` replaced by what the line assigned, the longest name first so `$SP` is not
/// read as `$S` followed by `P`. PowerShell names ignore case.
fn substitute(segment: &str, assigned: &[(String, String)]) -> String {
    let mut text = segment.to_owned();
    let mut ordered: Vec<&(String, String)> = assigned.iter().collect();
    ordered.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    for (name, value) in ordered {
        let braced = format!("${{{name}}}");
        text = text.replace(&braced, value);
        let bare = format!("${name}");
        let mut result = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.to_ascii_lowercase().find(&bare.to_ascii_lowercase()) {
            let after = &rest[at + bare.len()..];
            result.push_str(&rest[..at]);
            if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                result.push_str(&rest[at..at + bare.len()]);
            } else {
                result.push_str(value);
            }
            rest = after;
        }
        result.push_str(rest);
        text = result;
    }
    text
}

/// How long a conversation's area is reused before the disk is read again.
const AREA_TTL: Duration = Duration::from_secs(30);

static AREAS: LazyLock<Mutex<std::collections::HashMap<String, (Instant, Area)>>> =
    LazyLock::new(Default::default);

/// The area of a conversation rooted in `root`: the repository's main checkout and its worktrees,
/// minus the daemon's own (see `daemon_worktree`), and the system temp directory. Cached briefly,
/// because a hook runs in front of every tool call.
pub fn conversation_area(root: &Path) -> Area {
    let key = root.to_string_lossy().into_owned();
    if let Ok(areas) = AREAS.lock()
        && let Some((at, area)) = areas.get(&key)
        && at.elapsed() < AREA_TTL
    {
        return area.clone();
    }
    let area = Area::new(&checkouts_of(root), Some(&std::env::temp_dir())).with_daemon_root(
        std::env::var_os("NUCLEOS_WORKTREE_ROOT")
            .as_deref()
            .map(Path::new),
    );
    if let Ok(mut areas) = AREAS.lock() {
        // Expired entries go on every insert, bounding the map to one TTL's roots.
        areas.retain(|_, (at, _)| at.elapsed() < AREA_TTL);
        areas.insert(key, (Instant::now(), area.clone()));
    }
    area
}

/// Every checkout of the repository `root` belongs to, from the disk: the main one (whose `.git` is
/// a directory) and each `.git/worktrees/<name>/gitdir`, which names that worktree's `.git` file.
fn checkouts_of(root: &Path) -> Vec<PathBuf> {
    let Some(main) = main_checkout_of(root) else {
        return Vec::new();
    };
    // `normalize_path` drops a POSIX path's leading `/`, which would make this cwd-relative: put
    // it back before reading the disk.
    let main = PathBuf::from(main);
    let main = if root.has_root() && !main.has_root() {
        Path::new("/").join(main)
    } else {
        main
    };
    let mut checkouts = vec![main.clone()];
    let Ok(entries) = std::fs::read_dir(main.join(".git").join("worktrees")) else {
        return checkouts;
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        let Ok(gitdir) = std::fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        let Some(worktree) = Path::new(gitdir.trim()).parent() else {
            continue;
        };
        let head = std::fs::read_to_string(admin.join("HEAD")).unwrap_or_default();
        if !daemon_worktree(worktree, &head) {
            checkouts.push(worktree.to_path_buf());
        }
    }
    checkouts
}

/// The daemon's own worktrees stay out of every conversation's area: a run's branch (under
/// `nucleos/`), the queue's merge workspaces (`integration-*`) and the post-merge gate's tree
/// (`postgate-<project>`). The gate's tree is checked out DETACHED, so only its directory prefix
/// identifies it; without that it would be writable by any chat while the gate measures it.
fn daemon_worktree(worktree: &Path, head: &str) -> bool {
    let name = worktree
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    head.trim().starts_with("ref: refs/heads/nucleos/")
        || [
            "integration-",
            "run-",
            "job-",
            crate::verify::postgate::POSTGATE_PREFIX,
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_area_counts_only_inside_within_and_is_restored_after() {
        let area = Area::new(
            &[PathBuf::from("C:/Projects/repo-wt")],
            Some(Path::new("C:/Temp")),
        );
        let workspace = fold_for_containment("C:/Projects/repo");
        let sibling = fold_for_containment("C:/Projects/repo-wt/core");
        assert!(!inside(&sibling, &workspace));
        assert!(within(&area, || inside(&sibling, &workspace)));
        assert!(!inside(&sibling, &workspace));
        // A sibling whose name merely starts the same is not inside.
        let lookalike = fold_for_containment("C:/Projects/repo-wt2/core");
        assert!(!within(&area, || inside(&lookalike, &workspace)));
    }

    /// The main checkout being in the area must not carry in the daemon's trees inside it.
    #[test]
    fn a_chat_rooted_at_the_main_checkout_does_not_reach_the_daemons_trees() {
        let main = PathBuf::from("C:/Projects/repo");
        let area = Area::new(std::slice::from_ref(&main), Some(Path::new("C:/Temp")));
        let workspace = fold(&main);
        let at = |path: &str| fold_for_containment(&normalize_path(path, None));
        let mut daemon = vec![
            "C:/Projects/repo/.nucleos/worktrees/postgate-repo/core/src/lib.rs",
            "C:/Projects/repo/.nucleos/worktrees/integration-3/Cargo.toml",
            "C:/Projects/repo/.nucleos/worktrees/run-5/src/a.rs",
            "C:/Projects/repo/.nucleos/worktrees/job-26",
            "C:/Projects/repo/.nucleos/worktrees",
            r"C:\Projects\repo\.nucleos\worktrees\run-5\src\a.rs",
        ];
        if cfg!(windows) {
            daemon.push("c:/projects/REPO/.Nucleos/Worktrees/run-5/x");
        }
        for path in daemon {
            let folded = at(path);
            assert!(
                !within(&area, || inside(&folded, &workspace)),
                "a chat reached {path}"
            );
        }
        for path in [
            "C:/Projects/repo/core/src/lib.rs",
            "C:/Projects/repo/.nucleos/notes.txt",
            "C:/Projects/repo/.nucleos/worktrees-old/x",
            "C:/Temp/gate.log",
        ] {
            let folded = at(path);
            assert!(
                within(&area, || inside(&folded, &workspace)),
                "a chat lost {path}"
            );
        }
        // The workspace's own trees are out even when the area omits the main checkout.
        let bare = Area::new(&[], None);
        let run = at("C:/Projects/repo/.nucleos/worktrees/run-5/src/a.rs");
        assert!(!within(&bare, || inside(&run, &workspace)));
    }

    /// A conversation (or a run) working in its own daemon tree is still inside it, and only it.
    #[test]
    fn a_run_in_its_own_tree_keeps_it_and_nothing_beside_it() {
        let main = PathBuf::from("C:/Projects/repo");
        let area = Area::new(std::slice::from_ref(&main), None);
        let at = |path: &str| fold_for_containment(path);
        let workspace = at("C:/Projects/repo/.nucleos/worktrees/run-5");
        let own = at("C:/Projects/repo/.nucleos/worktrees/run-5/src/a.rs");
        let other = at("C:/Projects/repo/.nucleos/worktrees/run-6/src/a.rs");
        let gate = at("C:/Projects/repo/.nucleos/worktrees/postgate-repo/x");
        let checkout = at("C:/Projects/repo/core/src/lib.rs");
        // Unattended: no area, its workspace only.
        assert!(inside(&own, &workspace));
        assert!(!inside(&other, &workspace));
        // A conversation rooted there.
        assert!(within(&area, || inside(&own, &workspace)));
        assert!(within(&area, || inside(&checkout, &workspace)));
        assert!(!within(&area, || inside(&other, &workspace)));
        assert!(!within(&area, || inside(&gate, &workspace)));
    }

    /// Under `NUCLEOS_WORKTREE_ROOT` the trees are wherever that names, and a checkout of the
    /// conversation that a human placed in the same directory stays in the area.
    #[test]
    fn the_configured_worktree_root_is_the_daemons_too() {
        let main = PathBuf::from("C:/Projects/repo");
        let sibling = PathBuf::from("C:/Trees/repo-feature");
        let area = Area::new(&[main.clone(), sibling], None)
            .with_daemon_root(Some(Path::new(r"C:\Trees")));
        let workspace = fold(&main);
        let at = |path: &str| fold_for_containment(path);
        assert!(!within(&area, || inside(
            &at("C:/Trees/postgate-repo/x"),
            &workspace
        )));
        assert!(!within(&area, || inside(
            &at("C:/Trees/run-5/x"),
            &workspace
        )));
        assert!(within(&area, || inside(
            &at("C:/Trees/repo-feature/src/a.rs"),
            &workspace
        )));
    }

    #[test]
    fn the_temp_directory_is_spelled_out_only_inside_within() {
        let area = Area::new(&[], Some(Path::new("C:/Temp")));
        let posix = Some(crate::command_reader::Shell::Posix);
        assert_eq!(expand_temp("$TEMP/gate.log", posix), None);
        within(&area, || {
            let temp = fold_for_containment("C:/Temp");
            assert_eq!(
                expand_temp("$TEMP/gate.log", posix),
                Some(format!("{temp}/gate.log"))
            );
            assert_eq!(
                expand_temp("%TEMP%\\x.log", None),
                Some(format!("{temp}/x.log"))
            );
            assert_eq!(
                expand_temp("$env:TEMP\\x.log", None),
                Some(format!("{temp}/x.log"))
            );
            assert_eq!(
                expand_temp("/tmp/x.log", posix),
                Some(format!("{temp}/x.log"))
            );
            assert_eq!(expand_temp("/tmp/x.log", None), None);
            assert_eq!(expand_temp("$TEMPLATE/x", posix), None);
            assert_eq!(expand_temp("$TEMP/$HOME/x", posix), None);
            assert_eq!(expand_temp("$HOME/x", posix), None);
        });
    }

    #[test]
    fn the_daemons_own_worktrees_are_left_out() {
        assert!(daemon_worktree(
            Path::new("C:/P/x"),
            "ref: refs/heads/nucleos/run-7\n"
        ));
        assert!(daemon_worktree(
            Path::new("C:/P/integration-3"),
            "ref: refs/heads/master"
        ));
        assert!(!daemon_worktree(
            Path::new("C:/P/nucleos-chat-perms"),
            "ref: refs/heads/fix/x"
        ));
    }

    /// The detached post-merge gate tree is the daemon's by directory alone, and is in no area,
    /// even with a worktree root outside the project.
    #[test]
    fn the_post_merge_gate_tree_is_left_out_of_the_area() {
        let project = Path::new("C:/Projects/repo");
        let postgate = crate::verify::postgate::postgate_worktree(project);
        let detached = "0123456789abcdef0123456789abcdef01234567
";
        assert!(
            daemon_worktree(&postgate, detached),
            "{}",
            postgate.display()
        );
        assert!(daemon_worktree(
            Path::new("C:/Users/me/.nucleos/worktrees/postgate-repo"),
            detached
        ));

        let dir = std::env::temp_dir().join(format!("nucleos-area-pg-{}", std::process::id()));
        let main = dir.join("repo");
        let gate = dir.join("worktrees/postgate-repo");
        std::fs::create_dir_all(main.join(".git/worktrees/postgate-repo")).unwrap();
        std::fs::create_dir_all(&gate).unwrap();
        let admin = main.join(".git/worktrees/postgate-repo");
        std::fs::write(
            admin.join("gitdir"),
            format!(
                "{}
",
                gate.join(".git").display()
            ),
        )
        .unwrap();
        std::fs::write(admin.join("HEAD"), detached).unwrap();

        let found = checkouts_of(&main)
            .iter()
            .map(|path| fold_for_containment(&normalize_path(&path.to_string_lossy(), None)))
            .collect::<Vec<_>>();
        let gate_folded = fold_for_containment(&normalize_path(&gate.to_string_lossy(), None));
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            !found.contains(&gate_folded),
            "the gate tree is not a conversation's checkout: {found:?}"
        );
        assert!(
            !found.iter().any(|root| inside(&gate_folded, root)),
            "nothing in the area contains the gate tree: {found:?}"
        );
    }

    #[test]
    fn the_guard_lets_a_conversation_into_its_checkouts_and_temp_and_no_further() {
        let root = Path::new("C:/Projects/repo");
        let area = Area::new(
            &[PathBuf::from("C:/Projects/repo-wt")],
            Some(Path::new("C:/Temp")),
        );
        let bash = |command: &str| serde_json::json!({ "command": command });
        let guard = |command: &str| judge_guard("Bash", &bash(command), root);
        let opens = [
            "cd /c/Projects/repo-wt && cargo test -p core",
            "cargo test > $TEMP/gate.log 2>&1",
            "python x.py > /tmp/gate.log",
        ];
        for command in opens {
            assert_eq!(guard(command), Some(JudgeGuard::OutsideTheRun), "{command}");
            assert_eq!(within(&area, || guard(command)), None, "{command}");
        }
        let still_out = [
            "cd /c/Projects/other && cargo test",
            "cat $HOME/notes.txt",
            "cp x ~/y",
            "cat $TEMP/../secret.txt",
        ];
        for command in still_out {
            assert_eq!(
                within(&area, || guard(command)),
                Some(JudgeGuard::OutsideTheRun),
                "{command}"
            );
        }
        // The sensitive-source guard does not move with the area.
        assert_eq!(
            within(&area, || guard("cat /c/Projects/repo-wt/.env")),
            Some(JudgeGuard::SensitiveSource)
        );
    }

    #[test]
    fn the_classifier_writes_into_a_sibling_checkout_only_inside_the_area() {
        let root = Path::new("C:/Projects/repo");
        let area = Area::new(&[PathBuf::from("C:/Projects/repo-wt")], None);
        let write =
            serde_json::json!({ "file_path": "C:/Projects/repo-wt/src/a.rs", "content": "" });
        let classify_write = || {
            classify(
                "Write",
                &write,
                Some(root),
                &crate::integrations::github::Policy::empty(),
                &crate::project::policy::ShellRules::default(),
                Unrecognized::AsksAPerson,
            )
            .decision
            .decision
        };
        assert_eq!(classify_write(), "deny");
        assert_eq!(within(&area, classify_write), "allow");
    }

    #[test]
    fn a_line_reads_the_variables_it_assigned_itself_inside_an_area() {
        // POSIX lines are spelled by `command_reader::parse`: go through `judge_guard` and `classify`.
        let area = Area::new(&[], Some(Path::new("C:/Temp")));
        let guard_of = |command: &str| {
            judge_guard(
                "Bash",
                &serde_json::json!({ "command": command }),
                Path::new("C:/Projects/repo"),
            )
        };
        let verdict_of = |command: &str| {
            let c = classify(
                "Bash",
                &serde_json::json!({ "command": command }),
                Some(Path::new("C:/Projects/repo")),
                &crate::integrations::github::Policy::empty(),
                &crate::project::policy::ShellRules::default(),
                Unrecognized::AsksAPerson,
            );
            (c.decision.decision, c.action_class)
        };
        let assigned = r#"S="C:/Temp/pad"; cargo test > "$S/gate.log" 2>&1"#;
        let spelled = r#"cargo test > "C:/Temp/pad/gate.log" 2>&1"#;
        let braced = r#"S="C:/Temp/pad"; cargo test > "$S/gate.log" 2>&1; echo ${S}/x"#;
        // `$SP` is never assigned, so it stays an unknown word.
        let unassigned = r#"S="C:/Temp/pad"; cargo test > "$S/gate.log" 2>&1; echo ${S}/x $SP"#;
        // Outside an area nothing is spelled out: the variable is unknown.
        assert_eq!(guard_of(assigned), Some(JudgeGuard::OutsideTheRun));
        within(&area, || {
            assert_eq!(guard_of(assigned), None);
            assert_eq!(guard_of(braced), None);
            assert_eq!(guard_of(unassigned), Some(JudgeGuard::OutsideTheRun));
            // The classifier sees what it would see for the literal path.
            assert_eq!(verdict_of(assigned), verdict_of(spelled));
            assert_ne!(verdict_of(assigned).0, "deny");
            // Not literal, so not recorded: the variable stays unknown.
            assert_eq!(
                guard_of(r#"S=$(pwd); cat "$S/x" > "$S/y""#),
                Some(JudgeGuard::OutsideTheRun)
            );
            // Only after the assignment.
            assert_eq!(
                guard_of(r#"cat "$S/x"; S=C:/Temp"#),
                Some(JudgeGuard::OutsideTheRun)
            );
            // PowerShell keeps its lexical spelling.
            let ps = spelled_out_powershell(r#"$L = "C:/Temp/a"; Get-Content $l"#).unwrap();
            assert!(ps.contains(r"C:/Temp/a"), "{ps}");
        });
    }

    /// A literal assignment is known only within its own scope: a subshell's or branch's is gone
    /// when the construct ends.
    #[test]
    fn an_assignment_does_not_leave_its_subshell_or_branch() {
        let area = Area::new(&[], Some(Path::new("C:/Temp")));
        let guard_of = |command: &str| {
            judge_guard(
                "Bash",
                &serde_json::json!({ "command": command }),
                Path::new("C:/Projects/repo"),
            )
        };
        within(&area, || {
            for command in [
                r#"(S=C:/Temp/pad); cargo test > "$S/gate.log""#,
                r#"if true; then S=C:/Temp/pad; fi; cargo test > "$S/gate.log""#,
            ] {
                assert_eq!(
                    guard_of(command),
                    Some(JudgeGuard::OutsideTheRun),
                    "{command}"
                );
            }
        });
    }

    /// Without an area an assigned variable stays unknown.
    #[test]
    fn outside_an_area_an_assigned_variable_stays_unknown() {
        assert_eq!(
            judge_guard(
                "Bash",
                &serde_json::json!({ "command": r#"S=C:/Temp/pad; cargo test > "$S/gate.log""# }),
                Path::new("C:/Projects/repo")
            ),
            Some(JudgeGuard::OutsideTheRun)
        );
    }

    #[test]
    fn a_conversations_area_holds_the_main_checkout_and_its_worktrees() {
        let dir = std::env::temp_dir().join(format!("nucleos-area-{}", std::process::id()));
        let main = dir.join("repo");
        let mine = dir.join("repo-feature");
        let run = dir.join("repo-run");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::create_dir_all(main.join(".git/worktrees/run")).unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        let admin = |name: &str, worktree: &Path, head: &str| {
            let admin = main.join(".git/worktrees").join(name);
            std::fs::write(
                admin.join("gitdir"),
                format!("{}\n", worktree.join(".git").display()),
            )
            .unwrap();
            std::fs::write(admin.join("HEAD"), head).unwrap();
            std::fs::write(
                worktree.join(".git"),
                format!("gitdir: {}\n", admin.display()),
            )
            .unwrap();
        };
        admin("feature", &mine, "ref: refs/heads/fix/x\n");
        admin("run", &run, "ref: refs/heads/nucleos/run-9\n");

        let mut found = checkouts_of(&mine)
            .iter()
            .map(|path| fold_for_containment(&normalize_path(&path.to_string_lossy(), None)))
            .collect::<Vec<_>>();
        found.sort();
        let mut expected = [&main, &mine]
            .iter()
            .map(|path| fold_for_containment(&normalize_path(&path.to_string_lossy(), None)))
            .collect::<Vec<_>>();
        expected.sort();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(found, expected);
    }
}
