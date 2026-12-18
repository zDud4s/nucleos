//! `nucleos-core --push [<ref>]` and `nucleos-core --push-status`: the thin entry point over the
//! `push` module. It reads the daemon token like `--land` does, runs the (blocking) pipeline on a
//! blocking thread and prints the verdict. Exit code 0 only when the ref reached origin/master.

use crate::push::args::{self, USAGE};
use crate::push::daemon::Daemon;
use crate::push::engine::{self, Outcome};
use crate::push::real::RealEnv;
use crate::push::{git, status};
use crate::{daemon_client, token_store};

/// Handles the push flags. `false` when `args` carry none, so startup goes on.
pub async fn run_if_push(args: &[String]) -> bool {
    if args.iter().any(|a| args::is_status_flag(a)) {
        std::process::exit(print_status());
    }
    if !args.iter().any(|a| args::is_push_flag(a)) {
        return false;
    }
    let reference = match args::ref_from(args) {
        Ok(reference) => reference,
        Err(reason) => {
            eprintln!("{reason}\n{USAGE}");
            std::process::exit(2);
        }
    };
    std::process::exit(push(&reference).await);
}

fn print_status() -> i32 {
    let Some(data) = daemon_client::data_dir() else {
        eprintln!("no data directory");
        return 1;
    };
    match status::read(&status::dir_in(&data)) {
        Some(text) => {
            print!("{text}");
            0
        }
        None => {
            println!("no push has run yet");
            0
        }
    }
}

async fn push(reference: &str) -> i32 {
    let token = match token_store::load_daemon_token() {
        Ok(Some(token)) => token,
        _ => {
            eprintln!("no daemon token stored yet — start the daemon once to generate one");
            return 1;
        }
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = match git::repo_root(&cwd) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("not inside a git repository: {error}");
            return 1;
        }
    };
    let Some(data) = daemon_client::data_dir() else {
        eprintln!("no data directory");
        return 1;
    };
    let state_dir = status::dir_in(&data);
    let sink = status::Sink::start(state_dir.clone());
    let handle = tokio::runtime::Handle::current();
    let daemon = Daemon::new(handle, token, root.to_string_lossy().into_owned());
    let reference = reference.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let mut env = RealEnv::new(root, state_dir, daemon, sink.clone());
        let report = engine::run(&mut env, &reference);
        sink.finish(&report);
        report
    })
    .await;
    match result {
        Ok(report) => {
            println!(
                "{}: {} (frozen {}, tip {}, {} fix rounds)",
                status::outcome_word(report.outcome),
                report.detail,
                report.frozen,
                report.tip,
                report.fix_rounds
            );
            i32::from(report.outcome != Outcome::Pushed)
        }
        Err(error) => {
            eprintln!("the push task died: {error}");
            1
        }
    }
}
