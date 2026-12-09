//! Starting the daemon that ships beside the shell in a release bundle.
//!
//! The shell may START it, but never owns it: the child is detached, never waited on and never
//! killed, so the daemon's lifecycle stays independent of the window.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where the bundled daemon sits: beside the shell executable.
pub fn bundled_daemon(shell_exe: &Path) -> PathBuf {
    shell_exe.with_file_name(format!("nucleos-core{}", std::env::consts::EXE_SUFFIX))
}

/// A daemon is started only from a release bundle, when nothing answers on the port and the
/// bundled binary is actually there.
pub fn should_spawn(release_bundle: bool, answered: bool, present: bool) -> bool {
    release_bundle && !answered && present
}

/// The arguments the shell gives the bundled daemon. On Windows it runs under `--supervise`, like
/// the logon task, so a daemon relaunched after an update is restarted if it fails; elsewhere the
/// daemon is started plain.
pub fn daemon_args(windows: bool) -> &'static [&'static str] {
    if windows {
        &["--supervise"]
    } else {
        &[]
    }
}

/// The directories launchd's default PATH holds; kept last so the system tools stay reachable.
#[cfg(any(target_os = "macos", test))]
const SYSTEM_PATH: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// PURE: the PATH the bundled daemon runs with on macOS. Mirrors `daemon_path` in
/// `nucleos-base/src/autostart.rs` (the LaunchAgent's PATH); the shell does not depend on that crate.
///
/// An app started from Finder or at login inherits only `/usr/bin:/bin:/usr/sbin:/sbin`, so `claude`
/// in `~/.local/bin` and `codex`/`node`/`python3` from Homebrew look missing to the daemon. The user
/// directories come first, then `extra` in order (the login shell's PATH, then the inherited one),
/// then the system directories. Empty and relative entries are dropped; the first occurrence wins.
#[cfg(any(target_os = "macos", test))]
pub fn daemon_path(home: Option<&str>, extra: &[&str]) -> String {
    let home_bin = home
        .filter(|h| !h.is_empty())
        .map(|h| format!("{}/.local/bin", h.trim_end_matches('/')));
    let preferred = home_bin
        .into_iter()
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(String::from));
    let rest = extra
        .iter()
        .flat_map(|p| p.split(':'))
        .map(str::to_owned)
        .chain(SYSTEM_PATH.map(String::from));
    let mut entries: Vec<String> = Vec::new();
    for entry in preferred.chain(rest) {
        if entry.starts_with('/') && !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(":")
}

/// PURE: the PATH a login shell printed, i.e. its last non-empty line. A profile may print
/// banners before it, so only the last line counts.
#[cfg(any(target_os = "macos", test))]
pub fn login_path_from_output(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(str::to_owned)
}

/// The login shell's PATH (`$SHELL -l -c`), where Homebrew's `shellenv` usually lives, or `None`
/// when there is no shell, it fails, or it does not answer within two seconds.
#[cfg(target_os = "macos")]
fn login_shell_path() -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty())?;
    let mut child = Command::new(shell)
        .args(["-l", "-c", "printf '\\n%s\\n' \"$PATH\""])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    // Read on a helper thread: a process the profile backgrounds may hold the pipe open past the
    // shell's exit, and the timeout must still hold then.
    std::thread::spawn(move || {
        let mut out = String::new();
        if let Some(mut stdout) = stdout {
            let _ = stdout.read_to_string(&mut out);
        }
        let _ = tx.send(out);
    });
    let output = rx.recv_timeout(Duration::from_secs(2)).ok();
    let _ = child.kill();
    let _ = child.wait();
    login_path_from_output(&output?)
}

/// The PATH for the bundled daemon on macOS: user dirs, the login shell's PATH, the inherited PATH.
#[cfg(target_os = "macos")]
fn macos_daemon_path() -> String {
    let home = std::env::var("HOME").ok();
    let login = login_shell_path();
    let inherited = std::env::var("PATH").ok();
    let extra: Vec<&str> = [login.as_deref(), inherited.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    daemon_path(home.as_deref(), &extra)
}

fn answers() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], 8791));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// Starts the bundled daemon when this is a release bundle and none answers. Never blocks the
/// caller: the probing happens on a std thread.
pub fn ensure_running() {
    if !cfg!(feature = "release-bundle") {
        return;
    }
    std::thread::spawn(|| {
        // A daemon started at logon may still be binding; a second primary would reconcile runs
        // before failing to bind, so give the port up to 10 x 500 ms to answer first.
        let mut answered = answers();
        for _ in 0..10 {
            if answered {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            answered = answers();
        }
        let Ok(shell_exe) = std::env::current_exe() else {
            return;
        };
        let exe = bundled_daemon(&shell_exe);
        if !should_spawn(true, answered, exe.is_file()) {
            return;
        }
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(daemon_args(cfg!(windows)));
        if let Some(dir) = exe.parent() {
            cmd.current_dir(dir);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(target_os = "macos")]
        cmd.env("PATH", macos_daemon_path());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
            cmd.creation_flags(0x0800_0000 | 0x0000_0200);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // Deliberately dropped: never waited on, never killed.
        let _ = cmd.spawn();
    });
}

/// Whether this build offers updates and runs the bundled daemon: release bundles only.
#[tauri::command]
pub fn updates_enabled() -> bool {
    cfg!(feature = "release-bundle")
}

/// How this shell was installed, which decides whether it may update itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallKind {
    AppImage,
    SystemPackage,
    Other,
}

/// Classifies the install from the executable path and whether `APPIMAGE` is set. An AppImage
/// mounts itself under a temp dir, but the variable wins regardless of where the exe sits.
/// Under `/usr/bin` or `/usr/lib` the package manager owns the files, so the shell must not
/// replace them itself.
pub fn install_kind_of(exe: &Path, appimage_env: bool) -> InstallKind {
    if appimage_env {
        InstallKind::AppImage
    } else if exe.starts_with("/usr/bin") || exe.starts_with("/usr/lib") {
        InstallKind::SystemPackage
    } else {
        InstallKind::Other
    }
}

/// How this shell was installed: an AppImage, a .deb/.rpm system package, or something else.
#[tauri::command]
pub fn install_kind() -> InstallKind {
    let exe = std::env::current_exe().unwrap_or_default();
    install_kind_of(&exe, std::env::var_os("APPIMAGE").is_some())
}

#[cfg(test)]
mod tests {
    use super::InstallKind;
    use std::path::{Path, PathBuf};

    #[test]
    fn install_kind_appimage_env_wins_even_under_usr_bin() {
        assert_eq!(
            super::install_kind_of(Path::new("/tmp/.mount_x/usr/bin/nucleos-shell"), true),
            InstallKind::AppImage
        );
        assert_eq!(
            super::install_kind_of(Path::new("/usr/bin/nucleos-shell"), true),
            InstallKind::AppImage,
            "APPIMAGE takes priority over /usr/bin"
        );
    }

    #[test]
    fn install_kind_usr_bin_is_a_system_package() {
        assert_eq!(
            super::install_kind_of(Path::new("/usr/bin/nucleos-shell"), false),
            InstallKind::SystemPackage
        );
    }

    #[test]
    fn install_kind_usr_lib_is_a_system_package() {
        assert_eq!(
            super::install_kind_of(Path::new("/usr/lib/nucleos/x"), false),
            InstallKind::SystemPackage
        );
    }

    #[test]
    fn install_kind_other_locations_are_other() {
        for p in [
            "/opt/nucleos/nucleos-shell",
            "C:/apps/nucleos/shell.exe",
            "/usrx/bin/nucleos-shell",
        ] {
            assert_eq!(
                super::install_kind_of(Path::new(p), false),
                InstallKind::Other,
                "{p}"
            );
        }
    }

    /// The shell starts a daemon only from a release bundle, when nothing answers on the port
    /// and the bundled binary is actually there.
    #[test]
    fn the_bundled_daemon_starts_only_from_a_release_bundle() {
        assert!(super::should_spawn(true, false, true));
        assert!(
            !super::should_spawn(false, false, true),
            "dev builds never spawn"
        );
        assert!(
            !super::should_spawn(true, true, true),
            "a daemon already answers"
        );
        assert!(
            !super::should_spawn(true, false, false),
            "no binary, nothing to spawn"
        );
    }

    #[test]
    fn only_windows_starts_the_daemon_under_the_supervisor() {
        assert_eq!(super::daemon_args(true), ["--supervise"]);
        assert!(super::daemon_args(false).is_empty());
    }

    #[test]
    fn the_bundled_daemon_sits_beside_the_shell() {
        let shell = Path::new("C:/apps/nucleos/shell.exe");
        let expected: PathBuf = Path::new("C:/apps/nucleos")
            .join(format!("nucleos-core{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(super::bundled_daemon(shell), expected);
    }

    #[test]
    fn the_daemon_path_puts_user_dirs_before_the_login_and_inherited_path() {
        let path = super::daemon_path(
            Some("/Users/me/"),
            &["/opt/x/bin:/usr/local/bin::.", "/usr/bin:/bin:/opt/x/bin"],
        );
        assert_eq!(
            path,
            "/Users/me/.local/bin:/opt/homebrew/bin:/usr/local/bin:/opt/x/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        assert_eq!(
            super::daemon_path(None, &[]),
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
    }

    #[test]
    fn the_login_path_is_the_last_non_empty_line() {
        assert_eq!(
            super::login_path_from_output("Welcome!\n\n/opt/homebrew/bin:/usr/bin\n\n").as_deref(),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        assert_eq!(super::login_path_from_output("\n \n"), None);
    }
}
