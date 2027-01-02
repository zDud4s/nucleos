//! Conflict markers caught before a resolution is gated, and the failure that leads the retry.
//!
//! A resolver run that completes with `<<<<<<<` lines still in its tree would otherwise spend a
//! whole gate to learn what `git diff --check` says in a second (request 2931: three attempts,
//! three gates, each red on rustfmt's "encountered diff marker"). `refuse_marked` (`land_finished`,
//! before it hands over or re-runs a gate) fails the attempt with the offending `file:line` list as
//! its gate output, where `release_unfinished` reads a failed gate's tail, so it is freed under
//! `MAX_RESOLUTION_ATTEMPTS` exactly like a red gate; `relabel_marked` swaps a red gate's output for
//! that list when markers were the cause. `before_gate` is the same verdict for the run's own
//! completion gate (`execution::runs::spawn`, through `derived::before_gate`; ticket #790).
//!
//! `lead_with_previous_failure` puts that carried failure (a marker list or a gate tail) at the
//! very top of the next attempt's prompt, so a retry is not a blind repeat of the last one.

use std::path::Path;
use std::time::Duration;

/// The header `release_unfinished` writes in front of a failed attempt's gate output when it carries
/// it onto the request's `output_tail`; `lead_with_previous_failure` looks for the last one.
pub(crate) const PREVIOUS_FAILURE: &str =
    "The previous resolution attempt failed the verification gate:";

/// The first line of a marker failure's gate output.
const MARKERS_HEADER: &str =
    "conflict markers are still in the resolution (`git diff --check`; the gate was not run):";

/// How many marker locations are listed; the rest are counted.
const MAX_LISTED: usize = 40;

/// How long the marker check may take before it is given up (the attempt then fails closed).
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// The `file:line` of every leftover conflict marker in `worktree`, against the first parent of
/// its HEAD.
///
/// `git diff --check HEAD^1` compares that parent (the merge's target side) with the WORKING TREE,
/// so a committed resolution and a merge still staged with markers in its files are both read. Any
/// failure to run git (spawn error, timeout, or an exit other than 0/2) is an `Err` carrying the
/// reason: the callers decide, and `before_gate` fails closed on it, since a tree that could not be
/// read is not a tree known to be clean (ticket #908).
pub(crate) async fn markers_in(worktree: &Path) -> Result<Vec<String>, String> {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(worktree)
        .args(["diff", "--check", "HEAD^1"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(CHECK_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("could not run git: {error}")),
        Err(_) => return Err(format!("git timed out after {}s", CHECK_TIMEOUT.as_secs())),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    read_check(output.status.code(), &stdout, &stderr)
}

/// The verdict of one `git diff --check` run: exit 0 is a clean diff, 2 is `--check` reporting, and
/// anything else (128 for a bad revision or repository, a signal) is git failing.
fn read_check(code: Option<i32>, stdout: &str, stderr: &str) -> Result<Vec<String>, String> {
    match code {
        Some(0) => Ok(Vec::new()),
        Some(2) => {
            let text = format!("{stdout}\n{stderr}");
            Ok(crate::execution::git_exec::conflict_marker_lines(&text))
        }
        other => Err(format!(
            "git diff --check exited {}: {}",
            other.map_or_else(|| "without a code".to_owned(), |c| c.to_string()),
            stderr.trim()
        )),
    }
}

/// What a marker failure stores as the attempt's gate output: the header and the locations.
pub(crate) fn marker_failure(markers: &[String]) -> String {
    let mut text = format!("{MARKERS_HEADER}\n");
    for location in markers.iter().take(MAX_LISTED) {
        text.push_str(&format!("  {location}\n"));
    }
    if markers.len() > MAX_LISTED {
        text.push_str(&format!("  ... and {} more\n", markers.len() - MAX_LISTED));
    }
    text.push_str(
        "Every `<<<<<<<`, `=======` and `>>>>>>>` line must be resolved and removed before the \
         merge is committed.",
    );
    text
}

/// Whether `run_id` is a conflict resolution's run.
pub(super) async fn is_resolution(pool: &sqlx::SqlitePool, run_id: i64) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM vcs_requests WHERE resolution_run_id = ?)",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// The gate verdict for a completed resolution run whose tree still has conflict markers, decided
/// without running the gate; `None` (any other run, or a tree verified clean) means the gate runs as it always did.
pub(crate) async fn before_gate(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    worktree: &Path,
) -> Option<crate::gate::GateOutcome> {
    if !is_resolution(pool, run_id).await {
        return None;
    }
    let markers = match markers_in(worktree).await {
        Ok(markers) => markers,
        Err(reason) => {
            // Fail closed: an unreadable tree is not known clean. The attempt is failed like a red
            // gate, so it is retried under `MAX_RESOLUTION_ATTEMPTS` and cannot wedge the resolver.
            tracing::warn!(
                run_id,
                %reason,
                "resolver: could not check a resolution for conflict markers; failed before its gate"
            );
            return Some(crate::gate::GateOutcome::Failed {
                exit_code: 1,
                output: format!(
                    "the conflict-marker check could not run ({reason}); the resolution is \
                     treated as unverified (the gate was not run)"
                ),
            });
        }
    };
    if markers.is_empty() {
        return None;
    }
    tracing::info!(
        run_id,
        markers = markers.len(),
        "resolver: a resolution left conflict markers; failed before its gate"
    );
    Some(crate::gate::GateOutcome::Failed {
        exit_code: 1,
        output: marker_failure(&markers),
    })
}

/// `land_finished`'s check before it hands over or re-gates a finished resolution: when its tree
/// still has conflict markers, the run's gate is recorded `failed` with the marker list (so
/// `release_unfinished` frees it under the cap and carries the list), and `true` says skip it.
pub(super) async fn refuse_marked(pool: &sqlx::SqlitePool, run_id: i64, worktree: &str) -> bool {
    let Some(crate::gate::GateOutcome::Failed { exit_code, output }) =
        before_gate(pool, run_id, Path::new(worktree)).await
    else {
        return false;
    };
    let recorded = sqlx::query(
        "UPDATE runs SET gate_status = 'failed', gate_exit_code = ?, gate_output = ? WHERE id = ?",
    )
    .bind(exit_code)
    .bind(output)
    .bind(run_id)
    .execute(pool)
    .await;
    if let Err(error) = recorded {
        tracing::warn!(%error, run_id, "resolver: could not record a resolution's conflict markers");
    }
    true
}

/// Before `release_unfinished` carries failed gates onto the requests in `ids_json`: a resolution
/// whose tree still has conflict markers gets the marker list as its gate output in place of the
/// gate's own red (rustfmt's "encountered diff marker" names one file, not every `file:line`).
/// Returns how many were relabelled; a run whose tree cannot be read keeps its gate output.
pub(super) async fn relabel_marked(pool: &sqlx::SqlitePool, ids_json: &str) -> usize {
    let runs: Vec<(i64, String)> = sqlx::query_as(
        "SELECT r.id, r.cwd FROM vcs_requests AS c
           JOIN runs AS r ON r.id = c.resolution_run_id
          WHERE r.status = 'completed' AND r.gate_status = 'failed'
            AND r.successor_run_id IS NULL AND r.cwd IS NOT NULL
            AND c.id IN (SELECT value FROM json_each(?))",
    )
    .bind(ids_json)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut relabelled = 0;
    for (run_id, worktree) in runs {
        // The gate is already red here, so an unreadable tree just keeps its own gate output.
        let Ok(markers) = markers_in(Path::new(&worktree)).await else {
            continue;
        };
        if markers.is_empty() {
            continue;
        }
        let written = sqlx::query("UPDATE runs SET gate_output = ? WHERE id = ?")
            .bind(marker_failure(&markers))
            .bind(run_id)
            .execute(pool)
            .await;
        match written {
            Ok(_) => relabelled += 1,
            Err(error) => tracing::warn!(
                %error,
                run_id,
                "resolver: could not record a resolution's conflict markers"
            ),
        }
    }
    relabelled
}

/// `prompt`, led by the most recent failure carried on the request's `output_tail`, if any.
///
/// The failure is what the last attempt got wrong (its marker list or its gate's tail); put first so
/// the agent reads it before the task, not after git's account of the conflict at the bottom.
pub(super) fn lead_with_previous_failure(prompt: String, output_tail: Option<&str>) -> String {
    let Some(failure) = output_tail
        .and_then(|tail| tail.rfind(PREVIOUS_FAILURE).map(|at| &tail[at..]))
        .map(|failure| failure[PREVIOUS_FAILURE.len()..].trim())
        .filter(|failure| !failure.is_empty())
    else {
        return prompt;
    };
    format!(
        "Previous attempt failed. {PREVIOUS_FAILURE}\n\
         {failure}\n\
         \n\
         Do not repeat it: fix exactly this in your resolution before you commit.\n\
         \n\
         ---\n\
         \n\
         {prompt}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_lines_are_read_off_git_diff_check() {
        let check = "core/src/a.rs:12: leftover conflict marker\n+<<<<<<< HEAD\n\
                     core/src/a.rs:14: trailing whitespace.\n+x \n\
                     core/src/a.rs:20: leftover conflict marker\n+>>>>>>> feat/x\n";
        assert_eq!(
            crate::execution::git_exec::conflict_marker_lines(check),
            vec!["core/src/a.rs:12".to_owned(), "core/src/a.rs:20".to_owned()]
        );
    }

    #[test]
    fn a_git_failure_is_an_error_not_a_clean_tree() {
        assert_eq!(read_check(Some(0), "", ""), Ok(Vec::new()));
        let report = "f.rs:3: leftover conflict marker\n+<<<<<<< HEAD\n";
        assert_eq!(
            read_check(Some(2), report, ""),
            Ok(vec!["f.rs:3".to_owned()])
        );
        let failed = read_check(Some(128), "", "fatal: bad revision 'HEAD^1'\n");
        assert!(failed.unwrap_err().contains("bad revision"));
        assert!(read_check(None, "", "").is_err());
    }

    #[test]
    fn a_marker_failure_names_every_location_up_to_the_cap() {
        let markers: Vec<String> = (1..=MAX_LISTED + 2).map(|n| format!("f.rs:{n}")).collect();
        let text = marker_failure(&markers);
        assert!(text.starts_with(MARKERS_HEADER), "{text}");
        assert!(text.contains("  f.rs:1\n"), "{text}");
        assert!(text.contains("... and 2 more"), "{text}");
    }

    #[test]
    fn the_next_prompt_leads_with_the_most_recent_failure() {
        let tail = format!(
            "CONFLICT (content): Merge conflict in seed.txt\n\n{PREVIOUS_FAILURE}\nold red\n\n\
             {PREVIOUS_FAILURE}\n{}",
            marker_failure(&["seed.txt:1".to_owned()])
        );
        let prompt = lead_with_previous_failure("You are resolving".to_owned(), Some(&tail));
        assert!(prompt.starts_with("Previous attempt failed."), "{prompt}");
        let (lead, rest) = prompt.split_once("---").expect("a lead, then the prompt");
        assert!(lead.contains("seed.txt:1"), "{lead}");
        assert!(
            !lead.contains("old red"),
            "only the latest failure leads: {lead}"
        );
        assert!(rest.trim_start().starts_with("You are resolving"), "{rest}");
    }

    #[test]
    fn a_first_attempt_prompt_is_left_alone() {
        let conflict = "CONFLICT (content): Merge conflict in seed.txt";
        for tail in [None, Some(conflict)] {
            assert_eq!(
                lead_with_previous_failure("You are resolving".to_owned(), tail),
                "You are resolving"
            );
        }
    }
}
