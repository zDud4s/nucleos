//! `nucleos-core --release-activate <project> <integration-branch> [--from <branch>]`: the owner's
//! one-off switch of a project to the integration/release flow (`execution/release_activation.rs`).
//!
//! It opens the database DIRECTLY and follows the contract of `settings_cli.rs`: it refuses (exit 3)
//! while a daemon answers or holds the instance lock, so no queue, gate or run can move under the
//! preconditions, and it never creates a missing database (exit 4). The release branch is not an
//! argument: it is the project's `release_branch` rule, which the owner sets first. Only the owner
//! runs this; the hook refuses it to a conductor like every flag but `--land`.

use std::path::Path;

use crate::daemon_client;
use crate::data_dir;
use crate::execution::release_activation::{Activation, activate_release};
use crate::instance_lock::InstanceLock;
use crate::settings_cli::{
    EXIT_DAEMON_LIVE, EXIT_FAILED, EXIT_NO_DATABASE, EXIT_OK, EXIT_USAGE, Outcome, PROBE_WAIT,
    daemon_answers_on, lock_exit_code,
};
use crate::storage;

pub const ACTIVATE_FLAG: &str = "--release-activate";
const FROM_FLAG: &str = "--from";

/// The release branch had to be merged into the source first: queued, run the command again after.
pub const EXIT_MERGE_QUEUED: i32 = 5;

pub const USAGE: &str = "\
usage: nucleos-core --release-activate <project-id> <integration-branch> [--from <branch>]

Creates <integration-branch> from <branch> (default: the project's `release_branch` rule), makes it the
branch the project lands on, and leaves the release branch to promotions only. Set the `release_branch`,
`gate_after_land` and `gate_command` rules first, let the queue, runs and trees finish, and stop the daemon.

exit codes: 0 done or already active | 1 refused | 2 bad arguments | 3 a daemon is running | 4 no database
            | 5 a merge was queued: start the daemon, let it land, stop it and run this again";

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    /// The flag is absent: `main` goes on.
    NotRelease,
    /// The flag is present and the rest does not parse.
    Usage(String),
    Activate {
        project_id: String,
        integration: String,
        from: Option<String>,
    },
}

/// PURE: parse `std::env::args().collect()` (program name first). Strict: a stray or flag-like operand
/// is a usage error, never ignored.
pub fn invocation(args: &[String]) -> Invocation {
    let operands = args.get(1..).unwrap_or(&[]);
    if !operands.iter().any(|arg| arg == ACTIVATE_FLAG) {
        return Invocation::NotRelease;
    }
    let value = |arg: &String| !arg.is_empty() && !arg.starts_with('-');
    let parsed = match operands {
        [flag, project, integration] if flag == ACTIVATE_FLAG => Some((project, integration, None)),
        [flag, project, integration, from, source]
            if flag == ACTIVATE_FLAG && from == FROM_FLAG && value(source) =>
        {
            Some((project, integration, Some(source.clone())))
        }
        _ => None,
    };
    match parsed {
        Some((project, integration, from)) if value(project) && value(integration) => {
            Invocation::Activate {
                project_id: project.clone(),
                integration: integration.clone(),
                from,
            }
        }
        _ => Invocation::Usage(format!(
            "{ACTIVATE_FLAG} takes <project-id> <integration-branch> [{FROM_FLAG} <branch>]"
        )),
    }
}

/// Activates against an open database whose settings are loaded: the root comes from the roster row
/// and the release branch from the project's rules.
async fn activate(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    integration: &str,
    from: Option<&str>,
) -> Result<(Activation, String), String> {
    let root: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let root = root
        .flatten()
        .ok_or_else(|| format!("no project `{project_id}` with a root in the roster"))?;
    let rules = crate::project::rules::autopilot(project_id).map_err(|e| e.to_string())?;
    let release = rules
        .release_branch()
        .ok_or_else(|| format!("`release_branch` is not set in the rules of {project_id}"))?
        .to_owned();
    let source = from.unwrap_or(&release);
    let outcome = activate_release(
        pool,
        project_id,
        Path::new(&root),
        &release,
        integration,
        source,
    )
    .await?;
    Ok((outcome, release))
}

fn outcome(code: i32, stdout: String, stderr: String) -> Outcome {
    Outcome {
        code,
        stdout,
        stderr,
    }
}

fn refused(code: i32, reason: impl std::fmt::Display) -> Outcome {
    outcome(code, String::new(), format!("release: {reason}\n"))
}

/// Run a parsed call against the database in `data_dir`, refusing when a daemon answers on `port`.
pub async fn run(data_dir: &Path, port: u16, call: Invocation) -> Outcome {
    let (project_id, integration, from) = match call {
        Invocation::Activate {
            project_id,
            integration,
            from,
        } => (project_id, integration, from),
        Invocation::Usage(reason) => {
            return refused(EXIT_USAGE, format!("{reason}\n\n{USAGE}"));
        }
        Invocation::NotRelease => {
            return refused(EXIT_USAGE, format!("nothing to do\n\n{USAGE}"));
        }
    };
    if daemon_answers_on(port, PROBE_WAIT).await {
        return refused(
            EXIT_DAEMON_LIVE,
            format!("a daemon answers on 127.0.0.1:{port}; stop it first and run this again"),
        );
    }
    let db_path = data_dir::db_path(data_dir);
    if !db_path.is_file() {
        return refused(
            EXIT_NO_DATABASE,
            format!("no database at {}", db_path.display()),
        );
    }
    let _lock = match InstanceLock::try_acquire(data_dir) {
        Ok(lock) => lock,
        Err(error) => return refused(lock_exit_code(&error), error),
    };
    let pool = match storage::open(&db_path).await {
        Ok(pool) => pool,
        Err(error) => {
            return refused(
                EXIT_FAILED,
                format!("cannot open {}: {error}", db_path.display()),
            );
        }
    };
    let result = match crate::settings::load(&pool).await {
        Ok(()) => activate(&pool, &project_id, &integration, from.as_deref()).await,
        Err(error) => Err(error.to_string()),
    };
    pool.close().await;
    match result {
        Ok((Activation::Activated { rerouted }, release)) => outcome(
            EXIT_OK,
            format!(
                "release: {project_id} now lands on `{integration}`; `{release}` moves by promotion only. {rerouted} parked request(s) rerouted. Start the daemon.\n"
            ),
            String::new(),
        ),
        Ok((Activation::AlreadyActive, _)) => outcome(
            EXIT_OK,
            format!(
                "release: {project_id} already lands on `{integration}`; nothing was written\n"
            ),
            String::new(),
        ),
        Ok((Activation::MergeQueued(id), release)) => refused(
            EXIT_MERGE_QUEUED,
            format!(
                "not active yet: request {id} merges `{release}` into the source branch. Start the daemon, let it land, stop it and run this again"
            ),
        ),
        Err(reason) => refused(EXIT_FAILED, reason),
    }
}

/// The whole `main` side. `None`: the flag is not on the command line. `Some(code)`: the command ran
/// (or was refused), its output is printed and flushed, and the process must exit with `code`.
pub async fn dispatch(args: &[String]) -> Option<i32> {
    use std::io::Write;
    let call = match invocation(args) {
        Invocation::NotRelease => return None,
        call => call,
    };
    let result = match data_dir::data_dir() {
        Ok(dir) => run(&dir, daemon_client::port(), call).await,
        Err(reason) => refused(EXIT_NO_DATABASE, reason),
    };
    print!("{}", result.stdout);
    eprint!("{}", result.stderr);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    Some(result.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    fn call() -> Invocation {
        Invocation::Activate {
            project_id: "nucleos".into(),
            integration: "integration".into(),
            from: None,
        }
    }

    #[test]
    fn the_command_line_is_parsed_strictly() {
        let base = [
            "nucleos-core",
            "--release-activate",
            "nucleos",
            "integration",
        ];
        assert_eq!(invocation(&argv(&base)), call());
        let mut with_from = base.to_vec();
        with_from.extend(["--from", "land/x"]);
        assert!(matches!(
            invocation(&argv(&with_from)),
            Invocation::Activate { from: Some(ref source), .. } if source == "land/x"
        ));
        assert_eq!(
            invocation(&argv(&["nucleos-core", "--land"])),
            Invocation::NotRelease
        );
        for bad in [
            &["nucleos-core", "--release-activate"][..],
            &["nucleos-core", "--release-activate", "nucleos"],
            &["nucleos-core", "--release-activate", "nucleos", "--from"],
            &[
                "nucleos-core",
                "x",
                "--release-activate",
                "nucleos",
                "integration",
            ],
            &[
                "nucleos-core",
                "--release-activate",
                "nucleos",
                "integration",
                "--from",
            ],
        ] {
            assert!(
                matches!(invocation(&argv(bad)), Invocation::Usage(_)),
                "{bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_live_daemon_refuses_the_command() {
        let dir = tempfile::tempdir().expect("a data dir");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("address").port();

        let result = run(dir.path(), port, call()).await;

        assert_eq!(result.code, EXIT_DAEMON_LIVE, "{}", result.stderr);
    }

    #[tokio::test]
    async fn a_data_dir_without_a_database_creates_nothing() {
        let dir = tempfile::tempdir().expect("a data dir");
        let free = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = free.local_addr().expect("address").port();
        drop(free);

        let result = run(dir.path(), port, call()).await;

        assert_eq!(result.code, EXIT_NO_DATABASE, "{}", result.stderr);
        assert!(!data_dir::db_path(dir.path()).exists());
    }

    #[tokio::test]
    async fn a_project_outside_the_roster_is_refused_by_name() {
        let pool = crate::testdb::fresh_pool().await;

        let err = activate(&pool, "ghost", "integration", None)
            .await
            .unwrap_err();

        assert!(err.contains("ghost"), "{err}");
    }
}
