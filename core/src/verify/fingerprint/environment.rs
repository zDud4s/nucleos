//! What this machine would run a verification with: its system, its architecture, the versions of
//! its tools and the variables that steer them. Two runs that differ here never share a green.
//!
//! Every tool is part of every key, also for a group that does not use it: a command such as
//! `bash scripts/gates.sh core` does not say what it runs, and a wrong guess would reuse a green
//! that no longer holds. Nothing here is remembered: a reading costs a fraction of a second, and a
//! remembered one would serve an old green right after an upgrade.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A tool that takes longer than this to print its version leaves the unit without a fingerprint.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The tools whose version is part of the identity, with the arguments that print it. Both Python
/// names are read because a command may use either, and on one machine they can differ. On Windows
/// bash comes with git, and a bare `bash` there can be the WSL launcher.
const TOOLS: &[(&str, &[&str])] = &[
    ("rustc", &["-vV"]),
    ("cargo", &["-V"]),
    ("cargo-nextest", &["nextest", "--version"]),
    ("node", &["--version"]),
    ("python", &["--version"]),
    ("python3", &["--version"]),
    ("go", &["version"]),
    ("git", &["--version"]),
    #[cfg(not(windows))]
    ("bash", &["--version"]),
];

/// The variables a unit inherits from the daemon that change what the tools do. A group names any
/// other one under `env:`.
const VARIABLES: [&str; 20] = [
    "CARGO_BUILD_TARGET",
    "CARGO_ENCODED_RUSTFLAGS",
    "CGO_ENABLED",
    "CI",
    "GOARCH",
    "GOEXPERIMENT",
    "GOFLAGS",
    "GOOS",
    "GOTOOLCHAIN",
    "NODE_ENV",
    "NODE_OPTIONS",
    "NUCLEOS_GATE_TEST_THREADS",
    "NUCLEOS_GATE_VITEST_ARGS",
    "PYTHONPATH",
    "RUSTC",
    "RUSTDOCFLAGS",
    "RUSTFLAGS",
    "RUSTUP_TOOLCHAIN",
    "RUST_MIN_STACK",
    "RUST_TEST_THREADS",
];
const VARIABLE_PREFIXES: [&str; 2] = ["CARGO_PROFILE_", "VITE_"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    /// Not installed.
    Absent,
    /// Installed, but it ended with an error. Holds the exit code and which file it was, so two
    /// different broken installs do not read the same.
    Failed(String),
    Version(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub os: String,
    pub arch: String,
    pub tools: BTreeMap<String, Tool>,
    /// A hash, never the values: this structure travels between machines.
    pub variables: String,
}

impl Environment {
    /// The text folded into a content hash. Every part is `\0`-terminated, and each kind of answer
    /// has its own marker, so no output can read as another kind.
    pub fn identity(&self) -> String {
        let mut out = format!(
            "os\0{}\0arch\0{}\0variables\0{}\0",
            self.os, self.arch, self.variables
        );
        for (name, tool) in &self.tools {
            let value = match tool {
                Tool::Absent => "-".to_string(),
                Tool::Failed(text) => format!("?{text}"),
                Tool::Version(text) => format!("v{text}"),
            };
            out.push_str(&format!("tool\0{name}\0{value}\0"));
        }
        out
    }
}

/// The path, size and modification time of the file a name runs.
fn file_identity(program: &str) -> String {
    let Some(path) = crate::health::resolve_program(program.as_ref()) else {
        return "unresolved".to_string();
    };
    let meta = std::fs::metadata(&path).ok();
    let modified = meta
        .as_ref()
        .and_then(|meta| meta.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_millis());
    format!(
        "{} {} {modified}",
        path.display(),
        meta.map_or(0, |meta| meta.len())
    )
}

/// Runs one tool in the daemon's own directory. `toolchain` is the Rust version the project pins.
/// `Err` when it did not answer in time: nothing is known then, not even that it is broken.
async fn probe(program: &str, args: &[&str], toolchain: Option<&str>) -> Result<Tool, String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(toolchain) = toolchain {
        command.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    crate::process_tree::spawn_in_own_group(&mut command);
    let output = match tokio::time::timeout(PROBE_TIMEOUT, command.output()).await {
        Err(_) => return Err(format!("{program} did not print its version in time")),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Tool::Absent),
        Ok(Err(error)) => return Err(format!("could not run {program}: {error}")),
        Ok(Ok(output)) => output,
    };
    let text = String::from_utf8_lossy(&output.stdout)
        .replace("\r\n", "\n")
        .trim()
        .to_string();
    if output.status.success() && !text.is_empty() {
        return Ok(Tool::Version(text));
    }
    Ok(Tool::Failed(format!(
        "{:?} {}",
        output.status.code(),
        file_identity(program)
    )))
}

/// The Rust version the worktree pins, when it is a plain name.
///
/// The tools are not run inside the worktree: its pin may name a compiler by path, so a branch
/// would choose a program for the daemon to run outside the sandbox. Only a name goes to rustup;
/// any other pin is still in the key through the bytes of its file.
fn pinned_toolchain(worktree: &Path) -> Option<String> {
    // rustup reads the older name first when both are there.
    let text = ["rust-toolchain", "rust-toolchain.toml"]
        .iter()
        .find_map(|name| std::fs::read_to_string(worktree.join(name)).ok())?;
    let channel = match text.parse::<toml_edit::DocumentMut>() {
        Ok(document) => document
            .get("toolchain")?
            .get("channel")?
            .as_str()?
            .to_string(),
        Err(_) => text.trim().to_string(),
    };
    let plain = channel.starts_with(|c: char| c.is_ascii_alphanumeric())
        && channel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    plain.then_some(channel)
}

/// Hex sha256 over the variables that matter, sorted by name.
fn variables_hash(all: impl Iterator<Item = (OsString, OsString)>) -> String {
    let kept: BTreeMap<String, String> = all
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .filter(|(name, _)| {
            VARIABLES.contains(&name.as_str())
                || VARIABLE_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .collect();
    let mut hasher = Sha256::new();
    for (name, value) in kept {
        hasher.update(format!("{name}\0{value}\0").as_bytes());
    }
    super::hex(hasher)
}

async fn read(worktree: &Path) -> Result<Environment, String> {
    let pinned = {
        let worktree = worktree.to_path_buf();
        tokio::task::spawn_blocking(move || pinned_toolchain(&worktree))
            .await
            .map_err(|error| format!("reading the pinned toolchain panicked: {error}"))?
    };
    // The variable wins over the file for the run itself, so it does here.
    let pinned = pinned.filter(|_| std::env::var_os("RUSTUP_TOOLCHAIN").is_none());
    let probes: Vec<_> = TOOLS
        .iter()
        .map(|&(name, args)| {
            let pinned = pinned.clone();
            let running = tokio::spawn(async move { probe(name, args, pinned.as_deref()).await });
            (name, running)
        })
        .collect();
    let mut tools = BTreeMap::new();
    for (name, running) in probes {
        let tool = running
            .await
            .map_err(|error| format!("reading {name} panicked: {error}"))??;
        tools.insert(name.to_string(), tool);
    }
    Ok(Environment {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        tools,
        variables: variables_hash(std::env::vars_os()),
    })
}

/// The environment a unit of `worktree` would run in, read now. `Err` leaves the unit without a
/// fingerprint: it runs, and its result is not reused.
pub async fn current(worktree: &Path) -> Result<Environment, String> {
    // The suites submit hundreds of requests; none of them is about this machine's tools.
    #[cfg(any(test, feature = "testkit"))]
    if let Some(fixed) = fixed::get(worktree) {
        return Ok(fixed);
    }
    read(worktree).await
}

/// The environment the tests see: the same one everywhere, unless a test sets its worktree's.
#[cfg(any(test, feature = "testkit"))]
pub mod fixed {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    use super::{BTreeMap, Environment, Tool};

    static SET: LazyLock<Mutex<HashMap<PathBuf, Environment>>> = LazyLock::new(Mutex::default);

    pub fn sample() -> Environment {
        let tools = [
            (
                "rustc",
                "rustc 1.97.1 (8bab26f4f 2026-07-14)\nhost: x86_64-pc-windows-gnu",
            ),
            ("cargo", "cargo 1.97.1"),
            ("node", "v26.15.1"),
            ("go", "go version go1.27.5"),
        ]
        .map(|(name, text)| (name.to_string(), Tool::Version(text.to_string())));
        Environment {
            os: "windows".into(),
            arch: "x86_64".into(),
            tools: BTreeMap::from(tools),
            variables: "none".into(),
        }
    }

    pub fn with(name: &str, tool: Tool) -> Environment {
        let mut environment = sample();
        environment.tools.insert(name.into(), tool);
        environment
    }

    pub fn set(worktree: &Path, environment: Environment) {
        let mut set = SET.lock().expect("the map is not poisoned");
        set.insert(worktree.to_path_buf(), environment);
    }

    pub(super) fn get(worktree: &Path) -> Option<Environment> {
        let set = SET.lock().expect("the map is not poisoned");
        Some(set.get(worktree).cloned().unwrap_or_else(sample))
    }
}

#[cfg(test)]
mod tests {
    use super::fixed::{sample, with};
    use super::*;

    #[test]
    fn absent_failed_and_answering_tools_differ() {
        let answers = [
            Tool::Absent,
            Tool::Failed("Some(1) /bin/node 10 1".into()),
            Tool::Failed("Some(1) /bin/node 10 2".into()),
            Tool::Version("v1".into()),
            Tool::Version("-".into()),
        ];
        let seen: std::collections::HashSet<String> = answers
            .into_iter()
            .map(|tool| with("node", tool).identity())
            .collect();
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn another_os_or_arch_moves_the_identity() {
        let linux = Environment {
            os: "linux".into(),
            ..sample()
        };
        let arm = Environment {
            arch: "aarch64".into(),
            ..sample()
        };
        assert_ne!(linux.identity(), sample().identity());
        assert_ne!(arm.identity(), sample().identity());
    }

    #[test]
    fn the_environment_survives_the_wire() {
        let text = serde_json::to_string(&sample()).unwrap();
        let back: Environment = serde_json::from_str(&text).unwrap();
        assert_eq!(back, sample());
    }

    #[test]
    fn only_the_variables_that_matter_move_the_hash() {
        let hash = |pairs: &[(&str, &str)]| {
            variables_hash(
                pairs
                    .iter()
                    .map(|(name, value)| (name.into(), value.into())),
            )
        };
        let none = hash(&[]);
        assert_eq!(none, hash(&[("HOME", "/home/a"), ("SESSION", "1")]));
        assert_ne!(none, hash(&[("RUSTFLAGS", "-Dwarnings")]));
        assert_ne!(none, hash(&[("VITE_MODE", "x")]));
        assert_eq!(
            hash(&[("CI", "1"), ("GOFLAGS", "-v")]),
            hash(&[("GOFLAGS", "-v"), ("CI", "1")])
        );
        assert!(!hash(&[("VITE_KEY", "hunter2")]).contains("hunter2"));
    }

    #[test]
    fn a_pin_is_used_only_when_it_is_a_plain_name() {
        let dir = tempfile::tempdir().unwrap();
        let pin = |name: &str, text: &str| {
            std::fs::write(dir.path().join(name), text).unwrap();
            pinned_toolchain(dir.path())
        };
        assert_eq!(pinned_toolchain(dir.path()), None);
        let toml = "rust-toolchain.toml";
        assert_eq!(
            pin(toml, "[toolchain]\nchannel = \"1.97.1\"\n").as_deref(),
            Some("1.97.1")
        );
        assert_eq!(pin(toml, "[toolchain]\npath = \"/tmp/evil\"\n"), None);
        assert_eq!(pin(toml, "[toolchain]\nchannel = \"/tmp/evil\"\n"), None);
        assert_eq!(pin(toml, "[toolchain]\nchannel = \"C:\\\\evil\"\n"), None);
        assert_eq!(pin(toml, "[toolchain]\nchannel = \"..\"\n"), None);
        assert_eq!(
            pin("rust-toolchain", "nightly-2026-12-01\n").as_deref(),
            Some("nightly-2026-12-01")
        );
        assert_eq!(pin("rust-toolchain", "../evil\n"), None);
    }

    #[tokio::test]
    async fn a_tool_that_does_not_exist_is_absent() {
        let tool = probe("nucleos-no-such-tool", &["--version"], None).await;
        assert_eq!(tool, Ok(Tool::Absent));
    }

    #[tokio::test]
    async fn a_tool_that_ends_with_an_error_is_failed_and_one_that_answers_has_a_version() {
        let failed = probe("git", &["no-such-subcommand"], None).await;
        assert!(matches!(failed, Ok(Tool::Failed(_))), "{failed:?}");
        let version = probe("git", &["--version"], None).await;
        assert!(matches!(version, Ok(Tool::Version(_))), "{version:?}");
    }
}
