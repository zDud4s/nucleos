//! The closed list of heavy commands the daemon runs for a leaf, scoped to its branch.
//!
//! `validate` is pure and fails closed: a character, flag, package or path it does not recognise
//! parks the run. Characters and flags are allow-lists rather than deny-lists, because a new
//! metacharacter or a new cargo flag must park until somebody has looked at it.

use crate::tree_job::model::Branch;
use crate::work_nodes::{normalise_glob, path_contained};

/// A command the daemon may run for this branch, already split into its program and arguments so
/// the runner never needs a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowed {
    pub argv: Vec<String>,
}

/// A command the daemon refuses to run; the run parks and asks for this decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub needs: String,
}

/// Every package of the workspace, by `[package] name` in its `Cargo.toml`, and its directory.
/// Written by hand so `validate` stays pure, so a crate added or moved in the root `Cargo.toml`
/// parks until it is listed here. `shell` is absent on purpose: it is excluded from the workspace,
/// so `-p shell` does not resolve and `--manifest-path` is its only way in.
const WORKSPACE_PACKAGES: &[(&str, &str)] = &[
    ("nucleos-core", "core"),
    ("nucleos-base", "core/crates/nucleos-base"),
    ("nucleos-app", "core/crates/nucleos-app"),
    ("nucleos-http", "core/crates/nucleos-http"),
    ("nucleos-daemon", "core/crates/nucleos-daemon"),
];

/// Every go module of the repository, by its directory (where its `go.mod` lies). Written by hand
/// for the same reason as `WORKSPACE_PACKAGES`: a module added or moved parks until it is listed.
const GO_MODULES: &[&str] = &[
    "sidecars/browser",
    "sidecars/echo",
    "sidecars/email",
    "sidecars/quota",
    "sidecars/remote",
    "sidecars/telegram",
    "sidecars/web",
];

/// The flags one parser accepts: `switches` stand alone, `valued` take `name value` or `name=value`.
struct Flags {
    switches: &'static [&'static str],
    valued: &'static [&'static str],
}

/// Off this list on purpose, among others: `--config`, `--target-dir`, `--artifact-dir`, `--fix`,
/// `--target` (it can name a spec file), `-Z`, `-C`, `--workspace`, `--all`, `--exclude`.
const CARGO_FLAGS: Flags = Flags {
    switches: &[
        "--lib",
        "--bins",
        "--tests",
        "--benches",
        "--examples",
        "--doc",
        "--all-targets",
        "--all-features",
        "--no-default-features",
        "--no-deps",
        "--no-run",
        "--no-fail-fast",
        "--keep-going",
        "--locked",
        "--frozen",
        "--offline",
        "--release",
        "--quiet",
        "-q",
        "--verbose",
        "-v",
        "-vv",
    ],
    valued: &[
        "-p",
        "--package",
        "--manifest-path",
        "--bin",
        "--test",
        "--bench",
        "--example",
        "--features",
        "-F",
        "--profile",
        "--jobs",
        "-j",
        "--color",
        "--message-format",
    ],
};

/// What `cargo test -- ...` hands the test binary. `--logfile` is off the list: it writes a file.
const TEST_BINARY_FLAGS: Flags = Flags {
    switches: &[
        "--nocapture",
        "--no-capture",
        "--show-output",
        "--ignored",
        "--include-ignored",
        "--exact",
        "--list",
    ],
    valued: &["--skip", "--test-threads"],
};

/// What `cargo clippy -- ...` hands the compiler: lint levels only, because the compiler's other
/// flags include `-C linker=<program>` and `-o <path>`.
const CLIPPY_LINT_FLAGS: Flags = Flags {
    switches: &[],
    valued: &["-D", "-W", "-A", "-F"],
};

/// Off this list on purpose, among others: `-exec`, `-toolexec`, `-vettool`, `-o`, `-c`, `-args`,
/// `-overlay`, `-modfile`, `-mod`, `-gcflags`, `-ldflags`, and the `*profile`, `-trace` and
/// `-outputdir` family, which write files.
const GO_TEST_FLAGS: Flags = Flags {
    switches: &[
        "-v",
        "-short",
        "-race",
        "-cover",
        "-failfast",
        "-json",
        "-benchmem",
    ],
    valued: &[
        "-run",
        "-skip",
        "-list",
        "-bench",
        "-benchtime",
        "-count",
        "-timeout",
        "-parallel",
        "-p",
        "-cpu",
        "-shuffle",
        "-tags",
    ],
};

/// One directory a command reaches, and whether a glob inside that directory is enough to hold it.
enum Scope {
    /// A `-p` package: the gate runs the crate's tests, and writing stays limited by owned paths.
    Package(String),
    /// A `--manifest-path` or go directory, which only a glob around it holds.
    Path(String),
}

impl Scope {
    fn dir(&self) -> &str {
        match self {
            Scope::Package(dir) | Scope::Path(dir) => dir,
        }
    }

    /// `glob` must already be `normalise_glob` output.
    fn held_by(&self, glob: &str) -> bool {
        path_contained(self.dir(), glob)
            || matches!(self, Scope::Package(dir) if glob_inside_package(glob, dir))
    }
}

/// Whether `glob` lies inside the package at `dir` and not inside a package nested in it: a glob
/// there belongs to the nested package alone.
fn glob_inside_package(glob: &str, dir: &str) -> bool {
    path_contained(glob, dir)
        && !WORKSPACE_PACKAGES.iter().any(|(_, other)| {
            *other != dir && path_contained(other, dir) && path_contained(glob, other)
        })
}

/// **Pure.** Whether the leaf may run `cmd`, given the globs its branch owns. Every path and
/// manifest the command names must lie inside one glob, every package must lie inside one or hold
/// one (see `glob_inside_package`), and it must name at least one: a command with no scope runs
/// over the whole workspace or the current directory.
pub fn validate(cmd: &str, branch_paths: &[String]) -> Result<Allowed, Parked> {
    allowed_argv(cmd, branch_paths)
        .map(|argv| Allowed { argv })
        .map_err(|reason| Parked {
            needs: format!("a decision on running {cmd:?}, refused because {reason}"),
        })
}

fn allowed_argv(cmd: &str, branch_paths: &[String]) -> Result<Vec<String>, String> {
    if let Some(bad) = cmd.chars().find(|c| !is_plain(*c)) {
        return Err(format!("the character {bad:?} is not plain command text"));
    }
    // A space is the only whitespace `is_plain` lets through.
    let tokens: Vec<&str> = cmd.split(' ').filter(|token| !token.is_empty()).collect();
    let off_the_list = || "only `cargo test|check|clippy` and `go test` are allowed".to_owned();
    let [program, subcommand, args @ ..] = tokens.as_slice() else {
        return Err(off_the_list());
    };
    let scopes: Vec<Scope> = match (*program, *subcommand) {
        ("cargo", "test" | "check" | "clippy") => cargo_scopes(subcommand, args)?,
        ("go", "test") => go_scopes(args)?,
        _ => return Err(off_the_list()),
    };
    if scopes.is_empty() {
        return Err("it names no package or path, so it is not narrowed to the branch".to_owned());
    }
    // A branch glob that does not normalise contains nothing, as in `work_nodes`.
    let globs: Vec<String> = branch_paths
        .iter()
        .filter_map(|glob| normalise_glob(glob).ok())
        .collect();
    for scope in &scopes {
        if !globs.iter().any(|glob| scope.held_by(glob)) {
            return Err(format!(
                "{:?} is outside the branch ({})",
                scope.dir(),
                branch_paths.join(", ")
            ));
        }
    }
    Ok(tokens.iter().map(|token| (*token).to_owned()).collect())
}

/// The only characters a command may hold. Everything a shell reads specially is absent, quotes
/// and the backslash included, so no quoting can smuggle one in.
fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '/' | ':' | '=' | ',')
}

/// The directories one cargo command reaches: each `-p` package and each `--manifest-path`.
fn cargo_scopes(subcommand: &str, args: &[&str]) -> Result<Vec<Scope>, String> {
    let (own, trailing) = match args.iter().position(|arg| *arg == "--") {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &args[args.len()..]),
    };
    let parsed = parse_flags("cargo", own, &CARGO_FLAGS)?;
    // Only `cargo test` takes a positional, and it is a test filter rather than a path.
    if subcommand != "test"
        && let Some(extra) = parsed.positional.first()
    {
        return Err(format!("`cargo {subcommand}` takes no argument {extra:?}"));
    }
    check_trailing(subcommand, trailing)?;

    let mut scopes = Vec::new();
    for (flag, value) in &parsed.values {
        match *flag {
            "-p" | "--package" => scopes.push(Scope::Package(package_dir(value)?)),
            "--manifest-path" => scopes.push(Scope::Path(manifest_dir(value)?)),
            _ => {}
        }
    }
    Ok(scopes)
}

/// The arguments after `--`, which cargo passes on to another program unread.
fn check_trailing(subcommand: &str, trailing: &[&str]) -> Result<(), String> {
    match subcommand {
        "test" => parse_flags("the test binary", trailing, &TEST_BINARY_FLAGS).map(|_| ()),
        "clippy" => {
            let parsed = parse_flags("clippy", trailing, &CLIPPY_LINT_FLAGS)?;
            // A positional here is an input file for the compiler.
            match parsed.positional.first() {
                Some(extra) => Err(format!("clippy takes no argument {extra:?} after `--`")),
                None => Ok(()),
            }
        }
        _ => match trailing.first() {
            Some(extra) => Err(format!("`cargo {subcommand}` passes on no {extra:?}")),
            None => Ok(()),
        },
    }
}

fn package_dir(name: &str) -> Result<String, String> {
    WORKSPACE_PACKAGES
        .iter()
        .find(|(package, _)| *package == name)
        .map(|(_, dir)| (*dir).to_owned())
        .ok_or_else(|| format!("{name:?} is not a known package of the workspace"))
}

/// The directory of a manifest, because the command runs over the package and not over the one
/// file. The root manifest has no directory to contain and is the whole workspace, so it parks.
fn manifest_dir(raw: &str) -> Result<String, String> {
    clean_path(raw)?
        .strip_suffix("/Cargo.toml")
        .map(str::to_owned)
        .ok_or_else(|| format!("the manifest {raw:?} is not a `Cargo.toml` inside a directory"))
}

/// The directories one `go test` reaches: `-C` itself and each package, resolved against it.
///
/// Under `-C <module>`, a `/...` package is a package of that module, so a glob inside the package
/// holds it (see `Scope::Package`) and `-C` itself reaches nothing more. Anywhere else every
/// directory is a `Scope::Path`, which only a glob around it holds.
fn go_scopes(args: &[&str]) -> Result<Vec<Scope>, String> {
    let (base, rest) = split_go_dir(args)?;
    let parsed = parse_flags("go test", rest, &GO_TEST_FLAGS)?;
    let base = base.map(clean_path).transpose()?;
    let in_module = base.as_deref().is_some_and(|dir| GO_MODULES.contains(&dir));
    let mut scopes = Vec::with_capacity(parsed.positional.len() + 1);
    for pattern in &parsed.positional {
        let (dir, recursive) = go_package_dir(pattern, base.as_deref())?;
        scopes.push(if in_module && recursive {
            Scope::Package(dir)
        } else {
            Scope::Path(dir)
        });
    }
    if !in_module || scopes.is_empty() {
        scopes.extend(base.map(Scope::Path));
    }
    Ok(scopes)
}

/// Takes a leading `-C`. Go only accepts it as the first flag, so anywhere else it is an unknown
/// flag to `parse_flags` and parks.
fn split_go_dir<'a, 'b>(args: &'b [&'a str]) -> Result<(Option<&'a str>, &'b [&'a str]), String> {
    let (value, rest) = match args {
        ["-C", value, rest @ ..] => (*value, rest),
        ["-C"] => return Err("`-C` has no directory".to_owned()),
        [first, rest @ ..] => match first.strip_prefix("-C=") {
            Some(value) => (value, rest),
            None => return Ok((None, args)),
        },
        [] => return Ok((None, args)),
    };
    if value.is_empty() || value.starts_with('-') {
        return Err("`-C` has no directory".to_owned());
    }
    Ok((Some(value), rest))
}

/// The directory a go package argument names. Only the `./` form is a directory: go reads a bare
/// `sidecars/email` as an import path. `...` is a wildcard anywhere in a pattern, so
/// `./sidecars/email...` also matches `sidecars/emailx`, and only a final `/...` stays in the
/// directory. Answers the directory and whether the pattern covers everything below it.
fn go_package_dir(pattern: &str, base: Option<&str>) -> Result<(String, bool), String> {
    if pattern != "." && !pattern.starts_with("./") {
        return Err(format!(
            "the go package {pattern:?} does not start with `./`"
        ));
    }
    let (dir, recursive) = match pattern.strip_suffix("/...") {
        Some(dir) => (dir, true),
        None => (pattern, false),
    };
    if dir.contains("...") {
        return Err(format!("the go package {pattern:?} has a partial `...`"));
    }
    let cleaned = match base {
        Some(base) => clean_path(&format!("{base}/{dir}")),
        None => clean_path(dir),
    }?;
    Ok((cleaned, recursive))
}

/// A path relative to the project root, in `normalise_glob` form, so `..`, an absolute path and
/// the root itself all park. A colon parks too: it names a drive or an NTFS stream.
fn clean_path(raw: &str) -> Result<String, String> {
    if raw.contains(':') {
        return Err(format!("the path {raw:?} holds a colon"));
    }
    normalise_glob(raw).map_err(|_| format!("the path {raw:?} is not inside the project"))
}

/// Flags with a value, by name, and the positional arguments of one command line.
struct Parsed<'a> {
    values: Vec<(&'a str, &'a str)>,
    positional: Vec<&'a str>,
}

/// Reads a command line against one flag list. A flag off the list, a valued flag with no value, or
/// a value that looks like another flag all fail.
fn parse_flags<'a>(tool: &str, args: &[&'a str], flags: &Flags) -> Result<Parsed<'a>, String> {
    let mut parsed = Parsed {
        values: Vec::new(),
        positional: Vec::new(),
    };
    let mut rest = args.iter().copied();
    while let Some(arg) = rest.next() {
        if !arg.starts_with('-') {
            parsed.positional.push(arg);
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg, None),
        };
        if inline.is_none() && flags.switches.contains(&name) {
            continue;
        }
        if !flags.valued.contains(&name) {
            return Err(format!("{arg:?} is not on the closed list for {tool}"));
        }
        let value = inline
            .or_else(|| rest.next())
            .filter(|value| !value.is_empty() && !value.starts_with('-'))
            .ok_or_else(|| format!("{name:?} has no value"))?;
        parsed.values.push((name, value));
    }
    Ok(parsed)
}

/// `scripts/heavy.py` exits with this when the machine is busy and the command did not run.
const HEAVY_BUSY_EXIT: i32 = 75;
/// Attempts per command while the broker answers busy. Far below any runaway, and the backoff
/// below bounds the wait: a command still busy after this is reported with its 75.
const MAX_BUSY_ATTEMPTS: u32 = 8;
const BUSY_BACKOFF_STEP: std::time::Duration = std::time::Duration::from_secs(15);

/// One process for the daemon to start: no shell, so `args` are passed as they stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: std::path::PathBuf,
    pub env: Vec<(String, String)>,
}

/// What one command left behind. `exit_code` is `None` when it never started or was killed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRun {
    pub command: String,
    pub exit_code: Option<i32>,
    pub output: String,
}

/// The result of a whole command list: all of it ran, or none of it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Ran(Vec<CommandRun>),
    Parked(Parked),
}

/// The process that runs `allowed` through the broker `heavy`, inside the branch's worktree. Cargo
/// gets the branch's own `CARGO_TARGET_DIR` and parks without one, since sharing a target dir
/// between branches is what the broker slots exist to avoid; `go` needs none. A branch with no
/// worktree (a docs branch) cannot run anything. Not pure: the env also carries the relocated tool
/// caches (`resources::caches`), read from this process's environment and dropped when the
/// worktree's `.nucleos/workflow/project.json` opts out. The env also names the tree job `tree_id`
/// so the broker queues its requests together.
pub fn heavy_invocation(
    allowed: &Allowed,
    branch: &Branch,
    tree_id: &str,
    heavy: &std::path::Path,
) -> Result<Invocation, Parked> {
    let command = allowed.argv.join(" ");
    let park = |why: &str| Parked {
        needs: format!("a decision on running {command:?}, because {why}"),
    };
    let Some(worktree) = branch.worktree.as_deref() else {
        return Err(park("the branch has no worktree to run it in"));
    };
    let kind = match allowed.argv.first().map(String::as_str) {
        Some("cargo") => "cargo",
        Some("go") => "go",
        _ => return Err(park("it is not a cargo or go command")),
    };
    let mut env = Vec::new();
    if kind == "cargo" {
        let Some(target_dir) = branch.target_dir.as_deref() else {
            return Err(park("the branch has no target dir of its own for cargo"));
        };
        env.push(("CARGO_TARGET_DIR".to_owned(), target_dir.to_owned()));
    }
    env.extend(crate::resources::caches::process_relocation_env());
    crate::resources::caches::apply_project_opt_out(&mut env, std::path::Path::new(worktree));
    env.push((
        crate::tree_job::slots::TREE_ID_ENV.to_owned(),
        tree_id.to_owned(),
    ));
    let mut args = vec![
        heavy.to_string_lossy().into_owned(),
        "--agent".to_owned(),
        branch.name.clone(),
        "--kind".to_owned(),
        kind.to_owned(),
        "--".to_owned(),
    ];
    args.extend(allowed.argv.iter().cloned());
    Ok(Invocation {
        program: crate::governance::autopilot::HOOK_INTERPRETER.to_owned(),
        args,
        cwd: std::path::PathBuf::from(worktree),
        env,
    })
}

/// Validates every command, then runs them in order through `run`, so a bad command or a branch
/// that cannot run one parks the list before anything starts. A mixed list with a command the
/// branch cannot run (say `[go test, cargo test]` on a branch with a worktree and no target dir)
/// therefore parks whole: `RunOutcome` carries no partial result. A non-zero exit is a result and
/// later commands still run; exit 75 (broker busy) is retried under `MAX_BUSY_ATTEMPTS`; a
/// command that never started (`exit_code: None`) is a result and is not retried.
pub async fn run_for_leaf<F, Fut>(
    commands: &[String],
    branch: &Branch,
    tree_id: &str,
    heavy: &std::path::Path,
    mut run: F,
) -> RunOutcome
where
    F: FnMut(Invocation) -> Fut,
    Fut: std::future::Future<Output = CommandRun>,
{
    let mut invocations = Vec::with_capacity(commands.len());
    for cmd in commands {
        let planned = validate(cmd, &branch.paths)
            .and_then(|allowed| heavy_invocation(&allowed, branch, tree_id, heavy));
        match planned {
            Ok(invocation) => invocations.push(invocation),
            Err(parked) => return RunOutcome::Parked(parked),
        }
    }
    let mut runs = Vec::with_capacity(invocations.len());
    for invocation in invocations {
        let mut attempt = 1;
        let result = loop {
            let result = run(invocation.clone()).await;
            if result.exit_code != Some(HEAVY_BUSY_EXIT) || attempt >= MAX_BUSY_ATTEMPTS {
                break result;
            }
            tokio::time::sleep(BUSY_BACKOFF_STEP * attempt).await;
            attempt += 1;
        };
        runs.push(result);
    }
    RunOutcome::Ran(runs)
}

/// Starts one invocation and waits for it, returning stdout then stderr as the output. A program
/// that cannot start is a result with no exit code and the reason as its output.
pub async fn spawn_heavy(invocation: Invocation) -> CommandRun {
    let command = std::iter::once(invocation.program.as_str())
        .chain(invocation.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let spawned = tokio::process::Command::new(&invocation.program)
        .args(&invocation.args)
        .current_dir(&invocation.cwd)
        .envs(invocation.env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    match spawned {
        Ok(out) => {
            let mut output = String::from_utf8_lossy(&out.stdout).into_owned();
            output.push_str(&String::from_utf8_lossy(&out.stderr));
            CommandRun {
                command,
                exit_code: out.status.code(),
                output,
            }
        }
        Err(err) => CommandRun {
            command,
            exit_code: None,
            output: format!("could not start {:?}: {err}", invocation.program),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{Allowed, Parked, validate};

    /// Typed on purpose: it pins `validate(&str, &[String]) -> Result<Allowed, Parked>`.
    fn check(cmd: &str, globs: &[&str]) -> Result<Allowed, Parked> {
        let branch_paths: Vec<String> = globs.iter().map(|glob| (*glob).to_owned()).collect();
        validate(cmd, &branch_paths)
    }

    fn assert_allowed(cmd: &str, globs: &[&str]) {
        match check(cmd, globs) {
            Ok(_) => {}
            Err(parked) => panic!(
                "{cmd:?} must be allowed for {globs:?}, parked with: {}",
                parked.needs
            ),
        }
    }

    /// Every refusal is a parked run with a decision to ask for, so `needs` is never blank.
    fn assert_parked(cmd: &str, globs: &[&str]) {
        match check(cmd, globs) {
            Ok(_) => panic!("{cmd:?} must be parked for {globs:?}"),
            Err(parked) => {
                let needs: &str = &parked.needs;
                assert!(
                    !needs.trim().is_empty(),
                    "{cmd:?} was parked with a blank `needs`"
                );
            }
        }
    }

    /// Asserts the clean command passes first, so a `validate` that parks everything cannot satisfy
    /// a refusal test, then that each suffix makes it park.
    fn assert_suffixes_park(clean: &str, suffixes: &[&str], globs: &[&str]) {
        assert_allowed(clean, globs);
        for suffix in suffixes {
            assert_parked(&format!("{clean}{suffix}"), globs);
        }
    }

    const CORE: &[&str] = &["core/**"];
    const BASE: &[&str] = &["core/crates/nucleos-base/**"];
    const EMAIL: &[&str] = &["sidecars/email/**"];

    #[test]
    fn cargo_test_check_and_clippy_accept_a_package_inside_the_branch() {
        for cmd in [
            "cargo test -p nucleos-core",
            "cargo check -p nucleos-core",
            "cargo clippy -p nucleos-core",
            "cargo test --package nucleos-core",
            "cargo test -p nucleos-core --lib tree_job::commands",
            "cargo clippy -p nucleos-core --all-targets -- -D warnings",
        ] {
            assert_allowed(cmd, CORE);
        }
        assert_allowed("cargo test -p nucleos-base", BASE);
        assert_allowed(
            "cargo test -p nucleos-core",
            &["sidecars/email/**", "core/**"],
        );
    }

    #[test]
    fn go_test_accepts_dash_c_and_paths_inside_the_branch() {
        for cmd in [
            "go test -C sidecars/email ./...",
            "go test -C sidecars/email -run TestSend ./...",
            "go test ./sidecars/email/...",
            "go test ./sidecars/email",
        ] {
            assert_allowed(cmd, EMAIL);
        }
    }

    #[test]
    fn a_package_outside_the_branch_is_parked() {
        assert_parked("cargo test -p nucleos-core", EMAIL);
        assert_parked("cargo check -p nucleos-core", BASE);
        assert_parked("cargo clippy --package nucleos-core", BASE);
        assert_parked("cargo test --package=nucleos-core", BASE);
        // A name the workspace does not have can only be outside the branch.
        assert_parked("cargo test -p serde", CORE);
        assert_parked("cargo test -p", CORE);
    }

    #[test]
    fn a_path_outside_the_branch_is_parked() {
        for cmd in [
            "go test -C sidecars/telegram ./...",
            "go test ./sidecars/telegram/...",
            "go test -C core ./...",
            // A shared name prefix is not containment: the boundary is a whole segment.
            "go test -C sidecars/emailx ./...",
            "go test ./sidecars/emailx/...",
            "go test -C /tmp/elsewhere ./...",
            "go test -C C:/elsewhere ./...",
            "go test -C",
        ] {
            assert_parked(cmd, EMAIL);
        }
    }

    #[test]
    fn every_scope_of_one_command_must_be_inside_the_branch() {
        assert_allowed("cargo test -p nucleos-core -p nucleos-base", CORE);
        assert_parked("cargo test -p nucleos-base -p nucleos-core", BASE);
        assert_parked(
            "cargo test -p nucleos-base --manifest-path core/Cargo.toml",
            BASE,
        );
        assert_allowed(
            "go test ./sidecars/email/... ./sidecars/telegram/...",
            &["sidecars/email/**", "sidecars/telegram/**"],
        );
        assert_parked(
            "go test ./sidecars/email/... ./sidecars/telegram/...",
            EMAIL,
        );
    }

    #[test]
    fn a_command_not_narrowed_to_the_branch_is_parked() {
        // With no scope, each of these runs over the whole workspace or the current directory.
        for cmd in [
            "cargo test",
            "cargo check",
            "cargo clippy --all-targets",
            "cargo test --workspace",
            "cargo test --all",
            "cargo test -p nucleos-core --workspace",
            "cargo test -p nucleos-core --all",
        ] {
            assert_parked(cmd, CORE);
        }
        for cmd in ["go test", "go test ./...", "go test ."] {
            assert_parked(cmd, EMAIL);
        }
        // A branch with no globs holds no path, so nothing can be inside it.
        assert_parked("cargo test -p nucleos-core", &[]);
        assert_parked("go test -C sidecars/email ./...", &[]);
    }

    #[test]
    fn command_separators_are_refused() {
        let separators = [
            "; whoami",
            ";whoami",
            ";",
            " && whoami",
            "&&whoami",
            " || whoami",
            " & whoami",
            "&",
            "\nwhoami",
            "\r\nwhoami",
        ];
        assert_suffixes_park("cargo test -p nucleos-core", &separators, CORE);
        assert_suffixes_park("go test -C sidecars/email ./...", &separators, EMAIL);
    }

    #[test]
    fn pipes_and_redirections_are_refused() {
        let plumbing = [
            " | tee out.txt",
            "|tee out.txt",
            " |& tee out.txt",
            " > out.txt",
            ">out.txt",
            " >> out.txt",
            " < in.txt",
            " 2> err.txt",
            " 2>&1",
        ];
        assert_suffixes_park("cargo test -p nucleos-core", &plumbing, CORE);
        assert_suffixes_park("go test -C sidecars/email ./...", &plumbing, EMAIL);
    }

    #[test]
    fn other_shell_metacharacters_are_refused_even_quoted() {
        let metacharacters = [
            " `whoami`",
            " $(whoami)",
            " $HOME",
            " %PATH%",
            " (whoami)",
            " {a,b}",
            " nucleos*",
            " nucleos?",
            " ~/x",
            " !x",
            " ^x",
            " # comment",
            " \"a;b\"",
            " 'a|b'",
            " \"$(whoami)\"",
        ];
        assert_suffixes_park("cargo test -p nucleos-core", &metacharacters, CORE);
        assert_suffixes_park("go test -C sidecars/email ./...", &metacharacters, EMAIL);
    }

    #[test]
    fn manifest_path_inside_the_branch_is_accepted() {
        for cmd in [
            "cargo test --manifest-path core/Cargo.toml",
            "cargo test --manifest-path=core/Cargo.toml",
            "cargo check --manifest-path core/crates/nucleos-base/Cargo.toml",
            "cargo clippy --manifest-path ./core/Cargo.toml",
            "cargo test -p nucleos-base --manifest-path core/Cargo.toml",
        ] {
            assert_allowed(cmd, CORE);
        }
        // The shell's package is outside the workspace, so a manifest is its only way in.
        assert_allowed(
            "cargo check --manifest-path shell/src-tauri/Cargo.toml",
            &["shell/src-tauri/**"],
        );
    }

    #[test]
    fn manifest_path_outside_the_branch_is_refused() {
        for cmd in [
            "cargo test --manifest-path shell/src-tauri/Cargo.toml",
            "cargo test --manifest-path=shell/src-tauri/Cargo.toml",
            "cargo check --manifest-path sidecars/email/Cargo.toml",
            "cargo clippy --manifest-path core-evil/Cargo.toml",
            // The root manifest is the whole workspace.
            "cargo test --manifest-path Cargo.toml",
            "cargo test --manifest-path /tmp/elsewhere/Cargo.toml",
            "cargo test --manifest-path C:/elsewhere/Cargo.toml",
            "cargo test --manifest-path //server/share/Cargo.toml",
            "cargo test --manifest-path",
            // An in-branch package does not vouch for the manifest beside it.
            "cargo test -p nucleos-core --manifest-path shell/src-tauri/Cargo.toml",
        ] {
            assert_parked(cmd, CORE);
        }
    }

    #[test]
    fn a_dot_dot_segment_never_passes_as_inside_the_branch() {
        for cmd in [
            "cargo test --manifest-path core/../shell/src-tauri/Cargo.toml",
            "cargo test --manifest-path=core/../shell/src-tauri/Cargo.toml",
            "cargo test --manifest-path ../elsewhere/Cargo.toml",
            "cargo test --manifest-path core/../../elsewhere/Cargo.toml",
            "cargo test --manifest-path core\\..\\..\\elsewhere\\Cargo.toml",
            // `normalise_glob` refuses `..` outright, even when the path would land back inside.
            "cargo test --manifest-path core/../core/Cargo.toml",
        ] {
            assert_parked(cmd, CORE);
        }
        for cmd in [
            "go test -C sidecars/email/../telegram ./...",
            "go test -C ../elsewhere ./...",
            "go test ./sidecars/email/../telegram/...",
            "go test ./sidecars/email/../../core/...",
            "go test ../elsewhere/...",
            // The path is relative to `-C`, which is inside; the result is not.
            "go test -C sidecars/email ../telegram/...",
        ] {
            assert_parked(cmd, EMAIL);
        }
    }

    #[test]
    fn commands_off_the_closed_list_are_parked_even_inside_the_branch() {
        for cmd in [
            "cargo build",
            "cargo build -p nucleos-core",
            "cargo run",
            "cargo run -p nucleos-core",
            "cargo fmt -p nucleos-core",
            "cargo install --path core",
            "cargo +nightly test -p nucleos-core",
            "cargo",
            // A prefix or a look-alike program is not on the list either.
            "RUSTFLAGS=-Dwarnings cargo test -p nucleos-core",
            "core/evil/cargo test -p nucleos-core",
            "cargo-evil test -p nucleos-core",
            "python scripts/heavy.py cargo test -p nucleos-core",
            "bash -c whoami",
            "whoami",
            "",
            "   ",
        ] {
            assert_parked(cmd, CORE);
        }
        for cmd in [
            "go build",
            "go build ./sidecars/email/...",
            "go build -C sidecars/email ./...",
            "go run ./sidecars/email",
            "go vet ./sidecars/email/...",
            "go generate ./sidecars/email/...",
            "go",
        ] {
            assert_parked(cmd, EMAIL);
        }
    }

    #[test]
    fn flags_that_run_another_program_or_write_elsewhere_are_parked() {
        for cmd in [
            "cargo test -p nucleos-core --config build.rustc-wrapper=whoami",
            "cargo --config build.rustc-wrapper=whoami test -p nucleos-core",
            "cargo test -p nucleos-core --target-dir elsewhere",
            "cargo clippy -p nucleos-core --fix",
        ] {
            assert_parked(cmd, CORE);
        }
        for cmd in [
            "go test -C sidecars/email -exec whoami ./...",
            "go test -C sidecars/email -toolexec whoami ./...",
            "go test -C sidecars/email -vettool=whoami ./...",
            "go test -C sidecars/email -o elsewhere ./...",
        ] {
            assert_parked(cmd, EMAIL);
        }
    }

    // A `-p <crate>` scope: a branch glob inside the crate's directory, and not inside a package
    // nested in that directory, is enough. The gate runs the crate's tests; writing stays limited
    // by the owned paths.

    #[test]
    fn a_glob_inside_the_crate_directory_allows_its_package() {
        for glob in [
            "core/src/tree_job/**",
            "core/src/tree_job/commands.rs",
            "core/src/**",
        ] {
            for cmd in [
                "cargo test -p nucleos-core",
                "cargo check -p nucleos-core",
                "cargo clippy -p nucleos-core",
            ] {
                assert_allowed(cmd, &[glob]);
            }
        }
    }

    #[test]
    fn a_test_filter_stays_allowed_under_a_glob_inside_the_crate() {
        assert_allowed(
            "cargo test -p nucleos-core --lib tree_job::close",
            &["core/src/tree_job/**"],
        );
    }

    #[test]
    fn a_glob_inside_a_nested_package_allows_that_package() {
        assert_allowed(
            "cargo test -p nucleos-base",
            &["core/crates/nucleos-base/src/**"],
        );
    }

    #[test]
    fn one_glob_inside_the_crate_is_enough_among_mixed_globs() {
        assert_allowed(
            "cargo test -p nucleos-core",
            &["sidecars/email/**", "core/src/tree_job/**"],
        );
    }

    #[test]
    fn a_glob_inside_a_nested_package_does_not_allow_the_outer_crate() {
        let nested: &[&str] = &["core/crates/nucleos-base/src/**"];
        assert_allowed("cargo test -p nucleos-base", nested);
        assert_parked("cargo test -p nucleos-core", nested);
    }

    #[test]
    fn a_glob_inside_the_outer_crate_does_not_allow_a_nested_package() {
        let outer: &[&str] = &["core/src/tree_job/**"];
        assert_allowed("cargo test -p nucleos-core", outer);
        assert_parked("cargo test -p nucleos-base", outer);
    }

    #[test]
    fn a_glob_outside_the_crate_directory_does_not_allow_it() {
        assert_allowed("cargo test -p nucleos-core", &["core/src/**"]);
        // A shared name prefix is not containment: the boundary is a whole segment.
        assert_parked("cargo test -p nucleos-core", &["core-evil/src/**"]);
        assert_parked("cargo test -p nucleos-core", &["shell/src/**"]);
    }

    #[test]
    fn every_package_of_one_command_must_hold_a_branch_glob() {
        let leaf: &[&str] = &["core/src/tree_job/**"];
        assert_allowed("cargo test -p nucleos-core", leaf);
        assert_parked("cargo test -p nucleos-core -p nucleos-base", leaf);
    }

    #[test]
    fn a_glob_that_does_not_normalise_holds_no_package() {
        assert_allowed("cargo test -p nucleos-core", &["core/src/**"]);
        assert_parked("cargo test -p nucleos-core", &["core/../shell/**"]);
    }

    #[test]
    fn a_manifest_path_gains_nothing_from_a_glob_inside_its_directory() {
        let leaf: &[&str] = &["core/src/tree_job/**"];
        assert_allowed("cargo test -p nucleos-core", leaf);
        assert_parked("cargo test --manifest-path core/Cargo.toml", leaf);
    }

    #[test]
    fn the_shell_is_no_package_even_for_a_glob_inside_its_directory() {
        assert_parked("cargo test -p shell", &["shell/src-tauri/src/**"]);
    }

    // Execution: the daemon runs the allowed commands through the broker, never through a shell.

    use super::{CommandRun, Invocation, RunOutcome, heavy_invocation, run_for_leaf, spawn_heavy};
    use crate::governance::autopilot::HOOK_INTERPRETER;
    use crate::tree_job::model::Branch;
    use std::future::ready;
    use std::path::{Path, PathBuf};

    const HEAVY_PY: &str = "C:/nucleos/scripts/heavy.py";
    const TREE_ID: &str = "job-1";
    const WORKTREE: &str = "C:/trees/leaf";
    const TARGET_DIR: &str = "C:/targets/leaf";
    /// Wide globs on purpose, so these tests do not lean on the `-p` containment rule above.
    const LEAF_GLOBS: &[&str] = &["core/**", "sidecars/email/**"];
    const CARGO_CMD: &str = "cargo test -p nucleos-core --lib tree_job::close";
    const GO_CMD: &str = "go test -C sidecars/email -run TestSend ./...";
    /// Past this many calls a retry is taken to be unbounded, so the test fails instead of hanging.
    const RUNAWAY_CALLS: usize = 1000;

    fn branch_with(worktree: Option<&str>, target_dir: Option<&str>) -> Branch {
        let paths: Vec<String> = LEAF_GLOBS.iter().map(|glob| (*glob).to_owned()).collect();
        let mut branch = Branch::new("leaf-one", &paths, "core", None);
        branch.worktree = worktree.map(str::to_owned);
        branch.target_dir = target_dir.map(str::to_owned);
        branch
    }

    fn leaf_branch() -> Branch {
        branch_with(Some(WORKTREE), Some(TARGET_DIR))
    }

    fn argv_of(cmd: &str) -> Vec<String> {
        cmd.split(' ').map(str::to_owned).collect()
    }

    fn invocation_for(cmd: &str, branch: &Branch) -> Invocation {
        let allowed = check(cmd, LEAF_GLOBS).expect("the command is inside the leaf's globs");
        heavy_invocation(&allowed, branch, TREE_ID, Path::new(HEAVY_PY))
            .expect("the leaf can run this command")
    }

    fn assert_invocation_parks(cmd: &str, branch: &Branch) {
        let allowed = check(cmd, LEAF_GLOBS).expect("the command is inside the leaf's globs");
        match heavy_invocation(&allowed, branch, TREE_ID, Path::new(HEAVY_PY)) {
            Ok(_) => panic!("{cmd:?} must park on this branch"),
            Err(parked) => assert!(
                !parked.needs.trim().is_empty(),
                "{cmd:?} was parked with a blank `needs`"
            ),
        }
    }

    /// What the closure of `run_for_leaf` received, so a test needs no derive on `Invocation`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Recorded {
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    }

    impl Recorded {
        fn of(invocation: &Invocation) -> Recorded {
            Recorded {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                cwd: invocation.cwd.clone(),
                env: invocation.env.clone(),
            }
        }

        /// The leaf's own command: what follows the broker's `--`.
        fn command(&self) -> String {
            let at = self
                .args
                .iter()
                .position(|arg| arg == "--")
                .expect("the broker's arguments end in `--`");
            self.args[at + 1..].join(" ")
        }
    }

    /// Runs `commands` with a closure that records each call and answers `exit_for(command,
    /// attempt)`, where `attempt` counts from 0 for each command.
    async fn run_scripted(
        commands: &[&str],
        branch: &Branch,
        mut exit_for: impl FnMut(&str, usize) -> Option<i32>,
    ) -> (RunOutcome, Vec<Recorded>) {
        let commands: Vec<String> = commands.iter().map(|cmd| (*cmd).to_owned()).collect();
        let mut calls: Vec<Recorded> = Vec::new();
        let outcome = run_for_leaf(
            &commands,
            branch,
            TREE_ID,
            Path::new(HEAVY_PY),
            |invocation: Invocation| {
                assert!(
                    calls.len() < RUNAWAY_CALLS,
                    "the runner kept calling past {RUNAWAY_CALLS} attempts"
                );
                let recorded = Recorded::of(&invocation);
                let command = recorded.command();
                let attempt = calls
                    .iter()
                    .filter(|call| call.command() == command)
                    .count();
                calls.push(recorded);
                let exit_code = exit_for(&command, attempt);
                ready(CommandRun {
                    output: format!("{command} attempt {attempt}"),
                    command,
                    exit_code,
                })
            },
        )
        .await;
        (outcome, calls)
    }

    fn expect_ran(outcome: RunOutcome) -> Vec<CommandRun> {
        match outcome {
            RunOutcome::Ran(runs) => runs,
            RunOutcome::Parked(parked) => panic!("must run, parked with: {}", parked.needs),
        }
    }

    fn expect_parked(outcome: RunOutcome) -> Parked {
        match outcome {
            RunOutcome::Parked(parked) => parked,
            RunOutcome::Ran(runs) => panic!("must park, ran {} commands", runs.len()),
        }
    }

    #[test]
    fn heavy_invocation_runs_cargo_through_the_interpreter_and_the_broker() {
        let invocation = invocation_for("cargo test -p nucleos-core", &leaf_branch());

        // The interpreter is the program, so no shell reads any of this.
        assert_eq!(invocation.program, HOOK_INTERPRETER);
        let expected: Vec<String> = [
            HEAVY_PY,
            "--agent",
            "leaf-one",
            "--kind",
            "cargo",
            "--",
            "cargo",
            "test",
            "-p",
            "nucleos-core",
        ]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
        assert_eq!(invocation.args, expected);
        assert_eq!(invocation.cwd, PathBuf::from(WORKTREE));
        let target_dirs: Vec<&str> = invocation
            .env
            .iter()
            .filter(|(key, _)| key == "CARGO_TARGET_DIR")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(target_dirs, [TARGET_DIR]);
    }

    #[test]
    fn heavy_invocation_leaves_the_allowed_argv_untouched() {
        let clippy = "cargo clippy -p nucleos-core --all-targets -- -D warnings";
        let invocation = invocation_for(clippy, &leaf_branch());

        let tail = &invocation.args[invocation.args.len() - argv_of(clippy).len()..];
        assert_eq!(tail, argv_of(clippy).as_slice());
    }

    #[test]
    fn heavy_invocation_runs_go_test_with_no_cargo_target_dir() {
        // A target dir on the branch is not handed to go, and go does not need one.
        for branch in [leaf_branch(), branch_with(Some(WORKTREE), None)] {
            let invocation = invocation_for(GO_CMD, &branch);

            assert_eq!(invocation.program, HOOK_INTERPRETER);
            let mut expected: Vec<String> = [HEAVY_PY, "--agent", "leaf-one", "--kind", "go", "--"]
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect();
            expected.extend(argv_of(GO_CMD));
            assert_eq!(invocation.args, expected);
            assert_eq!(invocation.cwd, PathBuf::from(WORKTREE));
            assert!(
                !invocation
                    .env
                    .iter()
                    .any(|(key, _)| key == "CARGO_TARGET_DIR"),
                "go must not carry CARGO_TARGET_DIR: {:?}",
                invocation.env
            );
        }
    }

    #[test]
    fn heavy_invocation_env_carries_the_block() {
        let _lock = crate::execution::worktree::test_env_lock();
        let previous = std::env::var_os("NUCLEOS_RESOURCES_CACHES_RELOCATE");
        unsafe { std::env::remove_var("NUCLEOS_RESOURCES_CACHES_RELOCATE") };
        let cargo = invocation_for(CARGO_CMD, &leaf_branch());
        let go = invocation_for(GO_CMD, &leaf_branch());
        if let Some(value) = previous {
            unsafe { std::env::set_var("NUCLEOS_RESOURCES_CACHES_RELOCATE", value) };
        }
        let sccache = crate::tree_job::open::dev_home()
            .join("caches")
            .join("sccache")
            .to_string_lossy()
            .into_owned();
        for invocation in [cargo, go] {
            let has = |key: &str, value: &str| {
                invocation
                    .env
                    .iter()
                    .any(|(name, found)| name == key && found == value)
            };
            assert!(has("SCCACHE_DIR", &sccache), "{:?}", invocation.env);
            assert!(has("NUCLEOS_CACHES_RELOCATE", "1"), "{:?}", invocation.env);
            assert!(
                invocation.env.iter().any(|(key, _)| key == "GOMODCACHE"),
                "{:?}",
                invocation.env
            );
        }
    }

    #[test]
    fn heavy_invocation_env_names_the_tree() {
        for cmd in [CARGO_CMD, GO_CMD] {
            let env = invocation_for(cmd, &leaf_branch()).env;
            let tree: Vec<&str> = env
                .iter()
                .filter(|(key, _)| key == "NUCLEOS_TREE_ID")
                .map(|(_, value)| value.as_str())
                .collect();
            assert_eq!(tree, [TREE_ID], "{env:?}");
        }
    }

    #[test]
    fn cargo_on_a_branch_with_no_target_dir_parks_rather_than_share_one() {
        assert_invocation_parks(CARGO_CMD, &branch_with(Some(WORKTREE), None));
    }

    #[test]
    fn a_branch_with_no_worktree_parks_every_command() {
        // A docs branch has neither; the target dir alone does not stand in for a worktree.
        assert_invocation_parks(CARGO_CMD, &branch_with(None, Some(TARGET_DIR)));
        assert_invocation_parks(CARGO_CMD, &branch_with(None, None));
        assert_invocation_parks(GO_CMD, &branch_with(None, None));
    }

    #[tokio::test]
    async fn run_for_leaf_hands_each_command_its_heavy_invocation() {
        let branch = leaf_branch();
        let (outcome, calls) = run_scripted(&[CARGO_CMD, GO_CMD], &branch, |_, _| Some(0)).await;

        assert_eq!(expect_ran(outcome).len(), 2);
        assert_eq!(
            calls,
            [
                Recorded::of(&invocation_for(CARGO_CMD, &branch)),
                Recorded::of(&invocation_for(GO_CMD, &branch)),
            ]
        );
    }

    #[tokio::test]
    async fn one_bad_command_parks_the_list_before_any_command_runs() {
        for bad in [
            "cargo build -p nucleos-core",
            "cargo test -p nucleos-core; whoami",
            "go test -C sidecars/telegram ./...",
        ] {
            for commands in [
                vec![bad, CARGO_CMD],
                vec![CARGO_CMD, bad],
                vec![CARGO_CMD, bad, GO_CMD],
            ] {
                let (outcome, calls) =
                    run_scripted(&commands, &leaf_branch(), |_, _| Some(0)).await;

                let parked = expect_parked(outcome);
                assert!(
                    parked.needs.contains(bad),
                    "`needs` must name {bad:?}: {}",
                    parked.needs
                );
                assert!(
                    calls.is_empty(),
                    "{commands:?} ran before parking: {calls:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_branch_that_cannot_run_the_command_parks_with_no_call() {
        for (cmd, branch) in [
            (CARGO_CMD, branch_with(Some(WORKTREE), None)),
            (CARGO_CMD, branch_with(None, Some(TARGET_DIR))),
            (GO_CMD, branch_with(None, None)),
        ] {
            let (outcome, calls) = run_scripted(&[cmd], &branch, |_, _| Some(0)).await;

            expect_parked(outcome);
            assert!(calls.is_empty(), "{cmd:?} ran before parking: {calls:?}");
        }
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_a_result_and_later_commands_still_run() {
        let exit_for = |command: &str, _: usize| Some(if command == CARGO_CMD { 101 } else { 0 });
        let (outcome, calls) = run_scripted(&[CARGO_CMD, GO_CMD], &leaf_branch(), exit_for).await;

        let runs = expect_ran(outcome);
        let results: Vec<(&str, Option<i32>)> = runs
            .iter()
            .map(|run| (run.command.as_str(), run.exit_code))
            .collect();
        assert_eq!(results, [(CARGO_CMD, Some(101)), (GO_CMD, Some(0))]);
        assert_eq!(runs[0].output, format!("{CARGO_CMD} attempt 0"));
        // A failure is not contention, so nothing is run twice.
        assert_eq!(calls.len(), 2);
    }

    #[tokio::test]
    async fn a_command_that_never_started_is_a_result_and_is_not_retried() {
        let exit_for = |command: &str, _: usize| (command != CARGO_CMD).then_some(0);
        let (outcome, calls) = run_scripted(&[CARGO_CMD, GO_CMD], &leaf_branch(), exit_for).await;

        let exits: Vec<Option<i32>> = expect_ran(outcome)
            .iter()
            .map(|run| run.exit_code)
            .collect();
        assert_eq!(exits, [None, Some(0)]);
        assert_eq!(calls.len(), 2);
    }

    /// Paused so that a backoff between attempts costs the test no real time.
    #[tokio::test(start_paused = true)]
    async fn exit_75_retries_the_same_invocation() {
        let exit_for = |_: &str, attempt: usize| Some(if attempt == 0 { 75 } else { 0 });
        let (outcome, calls) = run_scripted(&[CARGO_CMD], &leaf_branch(), exit_for).await;

        let runs = expect_ran(outcome);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].exit_code, Some(0));
        assert_eq!(runs[0].output, format!("{CARGO_CMD} attempt 1"));
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
    }

    #[tokio::test(start_paused = true)]
    async fn exit_75_that_never_clears_ends_in_a_bounded_result_of_75() {
        let (outcome, calls) = run_scripted(&[CARGO_CMD], &leaf_branch(), |_, _| Some(75)).await;

        let runs = expect_ran(outcome);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].exit_code, Some(75));
        // The upper end is `RUNAWAY_CALLS`, enforced by `run_scripted`.
        assert!(calls.len() >= 2, "it was never retried: {calls:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn contention_that_never_clears_does_not_stop_later_commands() {
        let exit_for = |command: &str, _: usize| Some(if command == CARGO_CMD { 75 } else { 0 });
        let (outcome, _) = run_scripted(&[CARGO_CMD, GO_CMD], &leaf_branch(), exit_for).await;

        let exits: Vec<Option<i32>> = expect_ran(outcome)
            .iter()
            .map(|run| run.exit_code)
            .collect();
        assert_eq!(exits, [Some(75), Some(0)]);
    }

    #[tokio::test]
    async fn an_empty_command_list_runs_nothing_and_never_parks() {
        // With no command to run, a docs branch has nothing missing either.
        for branch in [leaf_branch(), branch_with(None, None)] {
            let (outcome, calls) = run_scripted(&[], &branch, |_, _| Some(0)).await;

            assert!(expect_ran(outcome).is_empty());
            assert!(calls.is_empty());
        }
    }

    #[tokio::test]
    async fn spawn_heavy_returns_stdout_stderr_and_the_exit_code() {
        let scripts = tempfile::tempdir().expect("a temp dir for the script");
        let cwd = tempfile::tempdir().expect("a temp dir for the working directory");
        std::fs::write(cwd.path().join("cwd-marker.txt"), "").expect("the marker is written");
        let script = scripts.path().join("probe.py");
        std::fs::write(
            &script,
            "import os\n\
             import sys\n\
             print('stdout-line ' + os.environ['NUCLEOS_R5_PROBE'])\n\
             print('cwd-marker ' + str(os.path.exists('cwd-marker.txt')))\n\
             print('stderr-line', file=sys.stderr)\n\
             sys.exit(3)\n",
        )
        .expect("the script is written");

        let run = spawn_heavy(Invocation {
            program: HOOK_INTERPRETER.to_owned(),
            args: vec![script.to_string_lossy().into_owned()],
            cwd: cwd.path().to_path_buf(),
            env: vec![("NUCLEOS_R5_PROBE".to_owned(), "probe-value".to_owned())],
        })
        .await;

        assert_eq!(run.exit_code, Some(3), "output: {}", run.output);
        for expected in ["stdout-line probe-value", "cwd-marker True", "stderr-line"] {
            assert!(
                run.output.contains(expected),
                "{expected:?} is missing from: {}",
                run.output
            );
        }
    }

    #[tokio::test]
    async fn spawn_heavy_explains_a_program_that_does_not_exist() {
        let cwd = tempfile::tempdir().expect("a temp dir for the working directory");

        let run = spawn_heavy(Invocation {
            program: "nucleos-no-such-program-r5".to_owned(),
            args: Vec::new(),
            cwd: cwd.path().to_path_buf(),
            env: Vec::new(),
        })
        .await;

        assert_eq!(run.exit_code, None);
        assert!(
            !run.output.trim().is_empty(),
            "nothing explains the failure"
        );
    }
}
