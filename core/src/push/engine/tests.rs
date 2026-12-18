use super::*;
use std::collections::VecDeque;
use std::path::Path;

#[derive(Default)]
struct Fake {
    verdicts: VecDeque<Verdict>,
    pushes: VecDeque<PushResult>,
    origin: VecDeque<String>,
    ancestors: VecDeque<bool>,
    fix_ok: bool,
    merge_ok: bool,
    calls: Vec<String>,
    notified: Vec<(String, String)>,
    pushed: Vec<String>,
    landed: Vec<String>,
    fixes: u32,
}

fn red(job: &str) -> Verdict {
    Verdict::Red {
        job: job.into(),
        log_tail: "boom\n at x".into(),
    }
}

fn fake() -> Fake {
    Fake {
        fix_ok: true,
        merge_ok: true,
        origin: ["o0".to_owned()].into(),
        ancestors: [true].into(),
        ..Fake::default()
    }
}

impl PushEnv for Fake {
    fn resolve_ref(&mut self, r: &str) -> Result<String, String> {
        self.calls.push(format!("resolve {r}"));
        Ok("s0aaaaaaaaaaaa".into())
    }
    fn create_worktree(&mut self, branch: &str, _sha: &str) -> Result<PathBuf, String> {
        self.calls.push(format!("worktree {branch}"));
        Ok(PathBuf::from("wt"))
    }
    fn fetch_origin(&mut self) -> Result<String, String> {
        let next = if self.origin.len() > 1 {
            self.origin.pop_front()
        } else {
            self.origin.front().cloned()
        };
        Ok(next.unwrap())
    }
    fn is_ancestor(&mut self, _a: &str, _d: &str) -> Result<bool, String> {
        Ok(self.ancestors.pop_front().unwrap_or(true))
    }
    fn verify(&mut self, sha: &str, _w: &Path) -> Verdict {
        self.calls.push(format!("verify {sha}"));
        self.verdicts.pop_front().unwrap_or(Verdict::Green)
    }
    fn fix_run(
        &mut self,
        _w: &Path,
        _b: &str,
        job: &str,
        _l: &str,
        round: u32,
    ) -> Result<String, String> {
        self.calls.push(format!("fix {job} {round}"));
        self.fixes += 1;
        if self.fix_ok {
            Ok(format!("fix{}", self.fixes))
        } else {
            Err("agent died".into())
        }
    }
    fn merge_origin(&mut self, _w: &Path, o: &str) -> Result<String, String> {
        self.calls.push(format!("merge {o}"));
        if self.merge_ok {
            Ok(format!("m-{o}"))
        } else {
            Err("conflict".into())
        }
    }
    fn push(&mut self, sha: &str) -> PushResult {
        self.pushed.push(sha.into());
        self.pushes.pop_front().unwrap_or(PushResult::Pushed)
    }
    fn land_branch(&mut self, _w: &Path, b: &str) -> Result<String, String> {
        self.landed.push(b.into());
        Ok("ticket 7".into())
    }
    fn notify_owner(&mut self, t: &str, e: &str) -> Result<(), String> {
        self.notified.push((t.into(), e.into()));
        Ok(())
    }
    fn emit(&mut self, line: &str) {
        self.calls.push(format!("event {line}"));
    }
}

#[test]
fn green_ref_is_pushed_and_nothing_lands() {
    let mut env = fake();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Pushed);
    assert_eq!(env.pushed, vec!["s0aaaaaaaaaaaa"]);
    assert!(env.landed.is_empty());
    assert!(env.notified.is_empty());
    assert!(env.calls.contains(&"worktree push/s0aaaaaaa".to_owned()));
}

#[test]
fn red_is_fixed_then_pushed_and_fixes_return_to_master() {
    let mut env = fake();
    env.verdicts = [red("rust"), Verdict::Green].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Pushed);
    assert_eq!(report.fix_rounds, 1);
    assert_eq!(env.pushed, vec!["fix1"], "the fixed tip is what goes out");
    assert_eq!(env.landed, vec!["push/s0aaaaaaa"]);
}

#[test]
fn three_fix_rounds_then_one_owner_decision_and_no_push() {
    let mut env = fake();
    env.verdicts = [red("a"), red("a"), red("a"), red("a")].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Escalated);
    assert_eq!(report.fix_rounds, 3);
    assert!(env.pushed.is_empty());
    assert!(env.landed.is_empty(), "unverified fixes are not returned");
    assert_eq!(env.notified.len(), 1);
    assert!(
        env.notified[0].1.contains("boom at x"),
        "evidence carries the log"
    );
    assert!(!env.notified[0].1.contains('\n'));
}

#[test]
fn a_dead_fix_run_still_burns_a_round() {
    let mut env = fake();
    env.fix_ok = false;
    env.verdicts = [red("a"), red("a"), red("a"), red("a")].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Escalated);
    assert_eq!(env.fixes, 3);
}

#[test]
fn inconclusive_verification_stops_without_a_decision() {
    let mut env = fake();
    env.verdicts = [Verdict::Inconclusive("queue timeout".into())].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Stopped);
    assert!(env.pushed.is_empty() && env.notified.is_empty());
}

#[test]
fn moved_origin_refreezes_once_on_the_combination() {
    let mut env = fake();
    env.origin = ["o1".to_owned(), "o2".to_owned()].into();
    env.ancestors = [false, true].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Pushed);
    assert_eq!(env.pushed, vec!["m-o2"]);
    assert_eq!(
        env.calls.iter().filter(|c| c.starts_with("verify")).count(),
        2
    );
}

#[test]
fn origin_moving_twice_stops_and_never_forces() {
    let mut env = fake();
    env.origin = [
        "o1".to_owned(),
        "o2".to_owned(),
        "o3".to_owned(),
        "o4".to_owned(),
    ]
    .into();
    env.ancestors = [false, false].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Stopped);
    assert!(env.pushed.is_empty());
}

#[test]
fn rejected_push_triggers_a_single_refreeze() {
    let mut env = fake();
    env.pushes = [PushResult::NotFastForward, PushResult::NotFastForward].into();
    env.origin = ["o1".to_owned(), "o2".to_owned(), "o3".to_owned()].into();
    env.ancestors = [true, true, true].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Stopped);
    assert_eq!(env.pushed.len(), 2, "one attempt per freeze, no more");
}

#[test]
fn red_on_the_combination_escalates() {
    let mut env = fake();
    env.origin = ["o1".to_owned(), "o2".to_owned()].into();
    env.ancestors = [false].into();
    env.verdicts = [Verdict::Green, red("web")].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Escalated);
    assert!(env.pushed.is_empty());
    assert_eq!(env.notified.len(), 1);
}

#[test]
fn merge_conflict_stops() {
    let mut env = fake();
    env.merge_ok = false;
    env.origin = ["o1".to_owned(), "o2".to_owned()].into();
    env.ancestors = [false].into();
    let report = run(&mut env, "master");
    assert_eq!(report.outcome, Outcome::Stopped);
    assert!(report.detail.contains("conflict"));
}
