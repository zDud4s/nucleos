//! The installed Codex CLI's version, probed once and cached, and the pretool-hook gate built on it.
//!
//! The pretool hook exists from Codex `0.166.0`. Anything this module cannot establish (never probed,
//! binary absent, output unparsable) refuses: the gate fails closed.

use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime};

use tokio::process::Command;

use super::runner::codex_program;

/// The first Codex version that ships the pretool hook.
pub const PRETOOL_FROM_VERSION: (u32, u32, u32) = (0, 166, 0);

/// How long `codex --version` may take (owner decision D11).
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// What one probe found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// The installed version, when the probe established it.
    pub version: Option<(u32, u32, u32)>,
    /// Why `version` is `None`.
    pub error: Option<String>,
    /// The binary's modification time when probed, to notice an upgrade.
    pub mtime: Option<SystemTime>,
    /// Whether a probe has run at all.
    pub probed: bool,
}

/// Parses `codex-cli 0.166.0`, a bare `0.166.0`, or a tail such as `0.167.0-alpha.1`.
pub fn parse_codex_version(text: &str) -> Option<(u32, u32, u32)> {
    let token = text
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    let core = token.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Whether `have` is at least `min`.
pub fn version_at_least(have: (u32, u32, u32), min: (u32, u32, u32)) -> bool {
    have >= min
}

fn show(version: (u32, u32, u32)) -> String {
    format!("{}.{}.{}", version.0, version.1, version.2)
}

/// PURE: the gate decision for one probe result.
fn decide(probe: &Probe) -> Result<(), String> {
    let required = show(PRETOOL_FROM_VERSION);
    if !probe.probed {
        return Err(format!(
            "the Codex version was never probed; the pretool hook needs Codex {required} or newer"
        ));
    }
    match probe.version {
        Some(have) if version_at_least(have, PRETOOL_FROM_VERSION) => Ok(()),
        Some(have) => Err(format!(
            "Codex {} is installed; the pretool hook needs Codex {required} or newer",
            show(have)
        )),
        None => Err(format!(
            "the installed Codex version is unknown ({}); the pretool hook needs Codex {required} or newer",
            probe.error.as_deref().unwrap_or("no reason recorded")
        )),
    }
}

fn binary_mtime(program: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(program).ok()?.modified().ok()
}

/// Runs `<codex> --version` (20 s timeout) and parses its stdout.
pub async fn probe_codex() -> Probe {
    let Some(program) = codex_program() else {
        return Probe {
            error: Some("Codex is not installed".to_string()),
            probed: true,
            ..Probe::default()
        };
    };
    let mtime = binary_mtime(&program);
    let mut cmd = Command::new(&program);
    cmd.arg("--version").kill_on_drop(true);
    let outcome = tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await;
    let (version, error) = match outcome {
        Err(_) => (
            None,
            Some(format!(
                "`codex --version` did not answer within {} s",
                PROBE_TIMEOUT.as_secs()
            )),
        ),
        Ok(Err(spawn)) => (
            None,
            Some(format!("`codex --version` did not run: {spawn}")),
        ),
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            match parse_codex_version(&stdout) {
                Some(version) => (Some(version), None),
                None => (
                    None,
                    Some(format!(
                        "unrecognised `codex --version` output: {}",
                        stdout.trim()
                    )),
                ),
            }
        }
    };
    Probe {
        version,
        error,
        mtime,
        probed: true,
    }
}

fn cache() -> &'static RwLock<Probe> {
    static CACHE: OnceLock<RwLock<Probe>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(Probe::default()))
}

/// Re-probes and stores the result.
pub async fn refresh() {
    let probe = probe_codex().await;
    if let Ok(mut slot) = cache().write() {
        *slot = probe;
    }
}

/// Re-probes when nothing is cached or the binary's mtime changed since the cached probe.
pub async fn refresh_if_stale() {
    let stale = match cache().read() {
        Ok(slot) => !slot.probed || codex_program().and_then(|p| binary_mtime(&p)) != slot.mtime,
        Err(_) => true,
    };
    if stale {
        refresh().await;
    }
}

/// `Ok` iff the cached probe found Codex at or above `PRETOOL_FROM_VERSION`. Fails closed.
pub fn pretool_supported() -> Result<(), String> {
    match cache().read() {
        Ok(slot) => decide(&slot),
        Err(_) => Err("the Codex version cache is unavailable".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_plain_version() {
        assert_eq!(
            parse_codex_version("codex-cli 0.166.0\n"),
            Some((0, 166, 0))
        );
        assert_eq!(parse_codex_version("0.166.0"), Some((0, 166, 0)));
    }

    #[test]
    fn parses_a_prerelease_version() {
        assert_eq!(
            parse_codex_version("codex-cli 0.167.0-alpha.1"),
            Some((0, 167, 0))
        );
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_codex_version(""), None);
        assert_eq!(parse_codex_version("command not found"), None);
        assert_eq!(parse_codex_version("1.2"), None);
    }

    #[test]
    fn a_version_below_the_minimum_is_refused_with_both_versions_named() {
        let probe = Probe {
            version: Some((0, 165, 2)),
            probed: true,
            ..Probe::default()
        };
        let reason = decide(&probe).unwrap_err();
        assert!(reason.contains("0.165.2"), "{reason}");
        assert!(reason.contains("0.166.0"), "{reason}");
        let ok = Probe {
            version: Some((0, 166, 0)),
            probed: true,
            ..Probe::default()
        };
        assert!(decide(&ok).is_ok());
    }

    #[test]
    fn an_absent_binary_is_refused() {
        let probe = Probe {
            error: Some("Codex is not installed".to_string()),
            probed: true,
            ..Probe::default()
        };
        assert!(decide(&probe).unwrap_err().contains("not installed"));
        assert!(decide(&Probe::default()).is_err());
    }
}
