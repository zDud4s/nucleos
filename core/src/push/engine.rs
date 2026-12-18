//! The push state machine: freeze, verify, self-fix, push, return fixes. Pure decisions over a
//! [`PushEnv`]; every effect is a call on the trait.

use super::env::{PushEnv, PushResult, Verdict};
use std::path::PathBuf;

/// Fix runs allowed before the push is given up.
pub const MAX_FIX_ROUNDS: u32 = 3;
/// Re-freezes on a moved origin (one, then stop).
pub const MAX_REFREEZES: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The tip is on origin/master.
    Pushed,
    /// Nothing was pushed; the reason is in the report. No owner decision was raised.
    Stopped,
    /// Nothing was pushed and ONE owner decision was raised with the evidence.
    Escalated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub outcome: Outcome,
    /// The frozen commit.
    pub frozen: String,
    /// The tip that was verified (and pushed, when `outcome` is `Pushed`).
    pub tip: String,
    pub fix_rounds: u32,
    pub detail: String,
}

struct Run {
    frozen: String,
    tip: String,
    fix_rounds: u32,
    worktree: Option<PathBuf>,
    branch: String,
}

impl Run {
    fn report(&self, outcome: Outcome, detail: impl Into<String>) -> Report {
        Report {
            outcome,
            frozen: self.frozen.clone(),
            tip: self.tip.clone(),
            fix_rounds: self.fix_rounds,
            detail: detail.into(),
        }
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(9)]
}

/// Runs the whole pipeline for `reference`. Never panics, never forces; always returns a verdict.
pub fn run(env: &mut dyn PushEnv, reference: &str) -> Report {
    // 1. FREEZE
    let frozen = match env.resolve_ref(reference) {
        Ok(sha) => sha,
        Err(e) => return early(format!("cannot resolve {reference}: {e}")),
    };
    let branch = format!("push/{}", short(&frozen));
    env.emit(&format!(
        "freeze {reference} -> {} on {branch}",
        short(&frozen)
    ));
    let worktree = match env.create_worktree(&branch, &frozen) {
        Ok(path) => path,
        Err(e) => {
            let mut r = early(format!("cannot create the worktree: {e}"));
            r.frozen = frozen.clone();
            r.tip = frozen;
            return r;
        }
    };
    let mut st = Run {
        tip: frozen.clone(),
        frozen,
        fix_rounds: 0,
        worktree: Some(worktree),
        branch,
    };
    // 2-3. VERIFY, SELF-FIX
    if let Some(done) = verify_and_fix(env, &mut st) {
        return done;
    }
    // 4. PUSH
    let report = push_tip(env, &mut st);
    // 5. RETURN FIXES (only what was really pushed)
    if report.outcome == Outcome::Pushed && st.tip != st.frozen {
        return return_fixes(env, &st, report);
    }
    report
}

fn early(detail: String) -> Report {
    Report {
        outcome: Outcome::Stopped,
        frozen: String::new(),
        tip: String::new(),
        fix_rounds: 0,
        detail,
    }
}

/// Verifies `st.tip`, fixing reds up to the limit. `None` means green; `Some` is the final report.
fn verify_and_fix(env: &mut dyn PushEnv, st: &mut Run) -> Option<Report> {
    let worktree = st.worktree.clone().expect("worktree is set after freeze");
    loop {
        env.emit(&format!("verify {}", short(&st.tip)));
        match env.verify(&st.tip, &worktree) {
            Verdict::Green => {
                env.emit(&format!("green {}", short(&st.tip)));
                return None;
            }
            Verdict::Inconclusive(why) => {
                env.emit(&format!("verify inconclusive: {why}"));
                return Some(
                    st.report(Outcome::Stopped, format!("verification did not run: {why}")),
                );
            }
            Verdict::Red { job, log_tail } => {
                if st.fix_rounds >= MAX_FIX_ROUNDS {
                    return Some(escalate(env, st, &job, &log_tail));
                }
                st.fix_rounds += 1;
                env.emit(&format!(
                    "red {job}; fix round {}/{MAX_FIX_ROUNDS}",
                    st.fix_rounds
                ));
                match env.fix_run(&worktree, &st.branch, &job, &log_tail, st.fix_rounds) {
                    Ok(tip) if tip != st.tip => st.tip = tip,
                    Ok(_) => env.emit("fix run left the tip unchanged"),
                    Err(e) => env.emit(&format!("fix run failed: {e}")),
                }
            }
        }
    }
}

fn escalate(env: &mut dyn PushEnv, st: &Run, job: &str, log_tail: &str) -> Report {
    let title = format!(
        "push of {} stopped: {job} still red after {MAX_FIX_ROUNDS} fix rounds",
        short(&st.frozen)
    );
    let evidence = format!(
        "frozen {} tip {} branch {}. Failing job: {job}. Log tail: {}",
        st.frozen,
        st.tip,
        st.branch,
        flat(log_tail)
    );
    let sent = env.notify_owner(&title, &evidence);
    env.emit(&format!("escalated: {title}"));
    let note = match sent {
        Ok(()) => String::new(),
        Err(e) => format!(" (owner decision could not be recorded: {e})"),
    };
    st.report(Outcome::Escalated, format!("{title}{note}"))
}

/// One line, bounded: decisions are single-line records.
fn flat(text: &str) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(1200).collect()
}

fn push_tip(env: &mut dyn PushEnv, st: &mut Run) -> Report {
    let mut refreezes = 0;
    loop {
        let origin = match env.fetch_origin() {
            Ok(sha) => sha,
            Err(e) => return st.report(Outcome::Stopped, format!("cannot read origin: {e}")),
        };
        if origin == st.tip {
            env.emit("origin already has the tip");
            return st.report(Outcome::Pushed, "origin already at the verified tip");
        }
        let descends = match env.is_ancestor(&origin, &st.tip) {
            Ok(d) => d,
            Err(e) => {
                return st.report(Outcome::Stopped, format!("cannot compare with origin: {e}"));
            }
        };
        if descends {
            env.emit(&format!("push {} (fast-forward)", short(&st.tip)));
            match env.push(&st.tip) {
                PushResult::Pushed => {
                    env.emit(&format!("pushed {}", short(&st.tip)));
                    return st.report(
                        Outcome::Pushed,
                        format!("pushed {} to origin/master", st.tip),
                    );
                }
                PushResult::Failed(e) => {
                    return st.report(Outcome::Stopped, format!("push failed: {e}"));
                }
                PushResult::NotFastForward => env.emit("origin moved during the push"),
            }
        }
        // Origin is not behind the tip (or moved while pushing): re-freeze on the combination, once.
        if refreezes >= MAX_REFREEZES {
            return st.report(
                Outcome::Stopped,
                "origin moved again after one re-freeze; nothing pushed",
            );
        }
        refreezes += 1;
        if let Err(report) = refreeze(env, st) {
            return report;
        }
    }
}

/// Merges the current origin into the worktree and verifies the combination once. A conflict stops
/// the push; a red is escalated, because it is a real finding the owner should see.
fn refreeze(env: &mut dyn PushEnv, st: &mut Run) -> Result<(), Report> {
    let worktree = st.worktree.clone().expect("worktree is set after freeze");
    let origin = env
        .fetch_origin()
        .map_err(|e| st.report(Outcome::Stopped, format!("cannot read origin: {e}")))?;
    env.emit(&format!(
        "origin moved to {}; re-freezing on the combination",
        short(&origin)
    ));
    st.tip = env.merge_origin(&worktree, &origin).map_err(|e| {
        st.report(
            Outcome::Stopped,
            format!("origin and the tip do not merge cleanly: {e}"),
        )
    })?;
    env.emit(&format!("verify {}", short(&st.tip)));
    match env.verify(&st.tip, &worktree) {
        Verdict::Green => {
            env.emit(&format!("green {}", short(&st.tip)));
            Ok(())
        }
        Verdict::Inconclusive(why) => {
            Err(st.report(Outcome::Stopped, format!("verification did not run: {why}")))
        }
        Verdict::Red { job, log_tail } => {
            let title = format!(
                "push of {} stopped: {job} red on the combination with the moved origin",
                short(&st.frozen)
            );
            let evidence = format!(
                "frozen {} combined tip {}. Failing job: {job}. Log tail: {}",
                st.frozen,
                st.tip,
                flat(&log_tail)
            );
            let note = match env.notify_owner(&title, &evidence) {
                Ok(()) => String::new(),
                Err(e) => format!(" (owner decision could not be recorded: {e})"),
            };
            Err(st.report(Outcome::Escalated, format!("{title}{note}")))
        }
    }
}

fn return_fixes(env: &mut dyn PushEnv, st: &Run, mut report: Report) -> Report {
    let worktree = st.worktree.clone().expect("worktree is set after freeze");
    match env.land_branch(&worktree, &st.branch) {
        Ok(ticket) => {
            env.emit(&format!(
                "fixes returned: {} queued to land in master",
                st.branch
            ));
            report.detail = format!(
                "{}; fixes: {} queued ({})",
                report.detail,
                st.branch,
                flat(&ticket)
            );
        }
        Err(e) => {
            env.emit(&format!("return-fixes failed: {e}"));
            report.detail = format!(
                "{}; WARNING fixes on {} were not queued: {e}",
                report.detail, st.branch
            );
        }
    }
    report
}

#[cfg(test)]
mod tests;
