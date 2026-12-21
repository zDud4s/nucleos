//! Which `bash` a composed command must start with. On Windows a bare `bash` on PATH resolves to
//! WSL's launcher (`System32\bash.exe`), which would run a gate under the wrong OS; Git for
//! Windows' own bash is the one the gate scripts are written for. On every other OS plain `bash`
//! is right.
//!
//! The lookup (`resolve`) touches the filesystem; the derivation (`bash_beside_git`) and the
//! quoting (`program_word`) are pure so they can be tested without the machine's layout.

use std::path::{Path, PathBuf};

/// Where Git for Windows installs by default; the answer when `git.exe` is not on PATH or no
/// `bash.exe` sits beside it.
pub const DEFAULT_WINDOWS_BASH: &str = "C:/Program Files/Git/bin/bash.exe";

/// The bash program as the first word of a command string: `bash` on non-Windows, else the
/// resolved Git bash path, quoted.
pub fn command_word() -> String {
    if cfg!(windows) {
        program_word(&resolve())
    } else {
        "bash".to_string()
    }
}

/// The program to hand to `Command::new`: bare `bash` on non-Windows, else the resolved Git bash
/// path (unquoted, since no shell splits it).
pub fn program() -> String {
    if cfg!(windows) {
        resolve()
    } else {
        "bash".to_string()
    }
}

/// `bash` stays bare; any other path is written with forward slashes and wrapped in double
/// quotes, so `gate::split_command` keeps a path with spaces as one argv word.
pub fn program_word(bash: &str) -> String {
    if bash == "bash" {
        return bash.to_string();
    }
    format!("\"{}\"", bash.replace('\\', "/"))
}

/// Git for Windows' `bash.exe`, found beside the first `git.exe` on PATH, else
/// [`DEFAULT_WINDOWS_BASH`].
pub fn resolve() -> String {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("git.exe"))
        .find(|git| git.is_file())
        .and_then(|git| bash_beside_git(&git))
        .filter(|bash| bash.is_file())
        .map(|bash| bash.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| DEFAULT_WINDOWS_BASH.to_string())
}

/// `<git root>/bin/bash.exe` for a `git.exe` at `<root>/cmd/git.exe`, `<root>/bin/git.exe` or
/// `<root>/mingw64/bin/git.exe` (also `mingw32`); `None` for any other layout.
pub fn bash_beside_git(git: &Path) -> Option<PathBuf> {
    let dir = git.parent()?;
    let name = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
    };
    let root = match name(dir).as_deref() {
        Some("cmd") => dir.parent()?,
        Some("bin") => {
            let up = dir.parent()?;
            match name(up).as_deref() {
                Some("mingw64" | "mingw32") => up.parent()?,
                _ => up,
            }
        }
        _ => return None,
    };
    Some(root.join("bin").join("bash.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_bash_stays_bare() {
        assert_eq!(program_word("bash"), "bash");
    }

    #[test]
    fn a_path_with_spaces_is_quoted_with_forward_slashes() {
        assert_eq!(
            program_word(r"C:\Program Files\Git\bin\bash.exe"),
            "\"C:/Program Files/Git/bin/bash.exe\""
        );
        let words = crate::gate::split_command(&format!(
            "{} scripts/gates.sh",
            program_word(DEFAULT_WINDOWS_BASH)
        ))
        .unwrap();
        assert_eq!(words, vec![DEFAULT_WINDOWS_BASH, "scripts/gates.sh"]);
    }

    #[test]
    fn bash_is_derived_from_each_git_layout() {
        let root = Path::new("C:/Git");
        let want = Some(root.join("bin").join("bash.exe"));
        assert_eq!(bash_beside_git(&root.join("cmd").join("git.exe")), want);
        assert_eq!(bash_beside_git(&root.join("bin").join("git.exe")), want);
        assert_eq!(
            bash_beside_git(&root.join("mingw64").join("bin").join("git.exe")),
            want
        );
        assert_eq!(bash_beside_git(&root.join("other").join("git.exe")), None);
    }

    #[test]
    fn the_spawn_program_matches_the_platform() {
        if cfg!(windows) {
            assert!(program().ends_with("bash.exe"), "{}", program());
        } else {
            assert_eq!(program(), "bash");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn the_command_word_is_plain_bash_off_windows() {
        assert_eq!(command_word(), "bash");
    }

    #[cfg(windows)]
    #[test]
    fn the_command_word_is_a_quoted_bash_exe_on_windows() {
        let word = command_word();
        assert!(
            word.starts_with('"') && word.ends_with("bash.exe\""),
            "{word}"
        );
    }
}
