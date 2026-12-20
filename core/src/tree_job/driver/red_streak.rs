//! A branch gate that goes red with the same failure again and again asks for a human triage
//! instead of another fixer run.
//!
//! The signature of a red gate entry is its sorted failed test names; with none, its first failure
//! line (`failures`, else `log_tail`), lowercased with digits masked. [`check`] counts the red
//! entries in a row that share the latest signature; at [`STREAK_LIMIT`] it parks the branch with a
//! question once per signature (`SEEN_KEY`). A different signature or a green restarts the count.
//! A red counts with the one before it only when the branch gained no commit of its own in between
//! (`own_commits` = 0, which a base-only catch-up merge keeps): a red after a fixer commit is the fix
//! ladder's business, which this never preempts. [`stamp`] records `head` and `own_commits` on the
//! latest red entry; with no readable git state nothing is stamped and no streak builds.
//! A fixer run that ends on a red branch with no new commit (the re-gate is skipped) adds one
//! strike to the count (`NOOP_KEY`) until a new gate entry arrives.

use serde_json::{Value, json};

use super::catchup::{git_ref, set_extra};
use super::red_hold::{SKIPPED_KEY, gated_head};
use super::{Park, git, persist};
use crate::state::AppState;
use crate::tree_job::model::Branch;
use crate::tree_job::store::TreeJob;

/// Consecutive same-signature reds that raise the decision.
pub(super) const STREAK_LIMIT: usize = 3;
/// The key of `Branch.extra` holding the signature the decision was raised for.
const SEEN_KEY: &str = "red_streak_raised";
/// The key of `Branch.extra` holding the fixer runs that ended on the current red gate with no new
/// commit: `{gates, seen, runs}`. It is void once the gate list grows.
const NOOP_KEY: &str = "red_streak_noop_fixes";
/// Longest run of the failure text carried by the question.
const EVIDENCE_MAX: usize = 1500;

/// The signature of one red gate entry.
fn entry_signature(entry: &Value) -> String {
    let mut ids: Vec<&str> = entry
        .get("failed_tests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if !ids.is_empty() {
        return ids.join(", ");
    }
    let first_line = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
    };
    let line = first_line("failures")
        .or_else(|| first_line("log_tail"))
        .unwrap_or("the gate failed without output");
    // A free-standing run of digits becomes one `#`, so counts, line numbers and timings do not
    // split a signature. Digits glued to a name (`boom-2`, `case_3`, `v2`) are part of it and stay.
    let mut masked = String::new();
    let mut keep_run = false;
    let mut prev: Option<char> = None;
    for c in line.to_lowercase().chars() {
        if !c.is_ascii_digit() {
            masked.push(c);
        } else {
            let run_start = !prev.is_some_and(|p| p.is_ascii_digit());
            if run_start {
                keep_run = prev.is_some_and(|p| p.is_ascii_alphabetic() || p == '_' || p == '-');
            }
            if keep_run {
                masked.push(c);
            } else if run_start {
                masked.push('#');
            }
        }
        prev = Some(c);
    }
    masked.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The latest red signature, how many red gates in a row carry it, and the newest such entry.
fn streak(branch: &Branch) -> Option<(String, usize, &Value)> {
    let mut found: Option<(String, usize, &Value)> = None;
    // The red entry just after the one being read: its `own_commits` says whether the branch moved.
    let mut newer: Option<&Value> = None;
    for entry in branch.gates.iter().rev() {
        match entry.get("verdict").and_then(Value::as_str) {
            Some("red") => {
                let signature = entry_signature(entry);
                if let Some((latest, count, _)) = found.as_mut() {
                    let unchanged =
                        newer.and_then(|newer| newer.get("own_commits")?.as_u64()) == Some(0);
                    if *latest != signature || !unchanged {
                        break;
                    }
                    *count += 1;
                } else {
                    found = Some((signature, 1, entry));
                }
                newer = Some(entry);
            }
            Some("green" | "inherited") => break,
            _ => {}
        }
    }
    // Fixer runs that ended without a new commit, so without a new gate, repeat the latest red.
    if let Some((_, count, _)) = found.as_mut() {
        *count += noop_strikes(branch);
    }
    found
}

/// The no-op fixer record of `branch`, valid only while no gate entry was added after it.
fn noop_record(branch: &Branch) -> Option<&Value> {
    branch
        .extra
        .get(NOOP_KEY)
        .filter(|rec| rec.get("gates").and_then(Value::as_u64) == Some(branch.gates.len() as u64))
}

/// Fixer runs that ended on the current red gate without a new commit.
fn noop_strikes(branch: &Branch) -> usize {
    noop_record(branch)
        .and_then(|rec| rec.get("runs")?.as_array())
        .map_or(0, Vec::len)
}

/// The record to store after the node's latest run `run` ended on a red branch that was not
/// re-gated, or `None` when the stored one already covers it. The first run seen for a gate count
/// is the one that produced that gate, so it is remembered but not counted.
fn record_noop(branch: &Branch, run: &str) -> Option<Value> {
    let gates = branch.gates.len();
    let Some(rec) = noop_record(branch) else {
        return Some(json!({"gates": gates, "seen": run, "runs": []}));
    };
    let mut runs: Vec<Value> = rec
        .get("runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let seen = rec.get("seen").and_then(Value::as_str);
    if seen == Some(run) || runs.iter().any(|r| r.as_str() == Some(run)) {
        return None;
    }
    runs.push(json!(run));
    Some(json!({"gates": gates, "seen": seen, "runs": runs}))
}

/// The sentence that tells whoever looks at the branch that its gate keeps failing the same way,
/// once at least two reds in a row agree.
pub(in crate::tree_job) fn note(branch: &Branch) -> Option<String> {
    let (signature, count, _) = streak(branch)?;
    (count >= 2).then(|| {
        format!("the branch gate is red {count} times in a row with the same failure: {signature}")
    })
}

#[derive(Debug, PartialEq)]
enum Outcome {
    /// Fewer than the limit: any earlier mark is stale.
    Reset,
    /// The decision for this signature already exists.
    Raised,
    Raise {
        signature: String,
        question: String,
    },
}

fn bounded(text: &str) -> String {
    match text.char_indices().nth(EVIDENCE_MAX) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

fn evaluate(branch: &Branch) -> Outcome {
    let Some((signature, count, entry)) = streak(branch) else {
        return Outcome::Reset;
    };
    if count < STREAK_LIMIT {
        return Outcome::Reset;
    }
    if branch.extra.get(SEEN_KEY).and_then(Value::as_str) == Some(signature.as_str()) {
        return Outcome::Raised;
    }
    let text = ["failures", "log_tail"]
        .iter()
        .filter_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|text| !text.is_empty())
        .unwrap_or("(no output)");
    let sha = gated_head(branch).unwrap_or_else(|| "unknown".to_owned());
    let question = format!(
        "The gate of branch {} is red {count} times in a row with the same failure; \
         the fixer is not relaunched again. Failing: {}\nFirst error lines:\n{}\nLast gate sha: {sha}",
        branch.name,
        bounded(&signature),
        bounded(text),
    );
    Outcome::Raise {
        signature,
        question,
    }
}

/// Records on the branch's latest red gate entry the head it measured (`head`) and how many commits
/// of the branch's own (first-parent, not merges) came after the previous stamped red's head
/// (`own_commits`). Does nothing when the latest entry is not an unstamped red or git cannot answer.
pub(super) async fn stamp(state: &AppState, job: &mut TreeJob, name: &str) -> Result<(), String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let Some(last) = branch.gates.last() else {
        return Ok(());
    };
    if last.get("verdict").and_then(Value::as_str) != Some("red") || last.get("head").is_some() {
        return Ok(());
    }
    let Some(git_branch) = branch.git_branch.as_deref() else {
        return Ok(());
    };
    let root = job.manifest.project_root.clone();
    let Ok(head) = git(&root, &["rev-parse", "--verify", &git_ref(git_branch)]).await else {
        return Ok(());
    };
    let head = head.trim().to_owned();
    let previous = branch
        .gates
        .iter()
        .rev()
        .skip(1)
        .find_map(|entry| entry.get("head")?.as_str())
        .map(str::to_owned);
    let own = match previous {
        Some(previous) => {
            let range = format!("{previous}..{head}");
            git(
                &root,
                &[
                    "rev-list",
                    "--count",
                    "--no-merges",
                    "--first-parent",
                    &range,
                ],
            )
            .await
            .ok()
            .and_then(|count| count.trim().parse::<u64>().ok())
        }
        None => None,
    };
    let Some(held) = job.manifest.branches.get_mut(name) else {
        return Ok(());
    };
    if let Some(map) = held.gates.last_mut().and_then(Value::as_object_mut) {
        map.insert("head".to_owned(), json!(head));
        if let Some(own) = own {
            map.insert("own_commits".to_owned(), json!(own));
        }
    }
    persist(&state.pool, job).await
}

/// Parks `name` with the triage question when its gate went red [`STREAK_LIMIT`] times with one
/// signature and no decision was raised for it yet. `Ok(true)` = parked, so no fixer runs.
pub(super) async fn check(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: &str,
    run: &str,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    // The catch-up left its skip mark: the branch has no new commit since its red gate, so the run
    // that just ended fixed nothing and counts as one more strike.
    if branch.extra.contains_key(SKIPPED_KEY) {
        if let Some(record) = record_noop(branch, run) {
            set_extra(job, name, NOOP_KEY, Some(record));
            persist(&state.pool, job).await?;
        }
    }
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    match evaluate(branch) {
        Outcome::Raised => Ok(false),
        Outcome::Reset => {
            if branch.extra.contains_key(SEEN_KEY) {
                set_extra(job, name, SEEN_KEY, None);
                persist(&state.pool, job).await?;
            }
            Ok(false)
        }
        Outcome::Raise {
            signature,
            question,
        } => {
            set_extra(job, name, SEEN_KEY, Some(json!(signature)));
            persist(&state.pool, job).await?;
            parks.push((node.to_owned(), question));
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red(tests: &[&str]) -> Value {
        json!({"verdict": "red", "failed_tests": tests, "failures": "", "log_tail": "",
               "head": "h", "own_commits": 0})
    }

    /// A red the branch reached with `own` commits of its own since the previous red.
    fn red_after(tests: &[&str], own: u64) -> Value {
        let mut entry = red(tests);
        entry["own_commits"] = json!(own);
        entry
    }

    #[test]
    fn a_red_after_a_fixer_commit_does_not_join_the_streak() {
        let b = branch(vec![
            red(&["a::t"]),
            red(&["a::t"]),
            red_after(&["a::t"], 1),
        ]);
        assert_eq!(evaluate(&b), Outcome::Reset);
        assert_eq!(note(&b), None);
        // The commit splits the streak: only the reds after it count.
        let b = branch(vec![
            red(&["a::t"]),
            red_after(&["a::t"], 1),
            red(&["a::t"]),
        ]);
        assert_eq!(evaluate(&b), Outcome::Reset);
        let b = branch(vec![
            red_after(&["a::t"], 2),
            red(&["a::t"]),
            red(&["a::t"]),
        ]);
        assert!(matches!(evaluate(&b), Outcome::Raise { .. }));
    }

    #[test]
    fn unstamped_reds_never_build_a_streak() {
        let bare = || json!({"verdict": "red", "failed_tests": ["a::t"]});
        let b = branch(vec![bare(), bare(), bare()]);
        assert_eq!(evaluate(&b), Outcome::Reset);
    }

    fn branch(gates: Vec<Value>) -> Branch {
        let mut branch = Branch::new("broker", &[], "core", None);
        branch.gates = gates;
        branch
    }

    #[test]
    fn three_reds_with_one_signature_raise_the_decision() {
        let b = branch(vec![red(&["a::t"]), red(&["a::t"]), red(&["a::t"])]);
        let Outcome::Raise { question, .. } = evaluate(&b) else {
            panic!("expected a raise");
        };
        assert!(question.contains("broker"));
        assert!(question.contains("3 times in a row"));
        assert!(question.contains("a::t"));
    }

    #[test]
    fn two_reds_then_a_different_one_raise_nothing() {
        let b = branch(vec![red(&["a::t"]), red(&["a::t"]), red(&["b::t"])]);
        assert_eq!(evaluate(&b), Outcome::Reset);
        let b = branch(vec![red(&["a::t"]), red(&["b::t"]), red(&["a::t"])]);
        assert_eq!(evaluate(&b), Outcome::Reset);
    }

    #[test]
    fn a_fourth_same_red_does_not_raise_again() {
        let mut b = branch(vec![red(&["a::t"]); 3]);
        let Outcome::Raise { signature, .. } = evaluate(&b) else {
            panic!("expected a raise");
        };
        b.extra.insert(SEEN_KEY.to_owned(), json!(signature));
        b.gates.push(red(&["a::t"]));
        assert_eq!(evaluate(&b), Outcome::Raised);
        // A green and three new reds start over.
        b.gates.push(json!({"verdict": "green"}));
        assert_eq!(evaluate(&b), Outcome::Reset);
    }

    /// Stores the record the skip path would store for the node's latest run `run`.
    fn strike(b: &mut Branch, run: &str) {
        if let Some(record) = record_noop(b, run) {
            b.extra.insert(NOOP_KEY.to_owned(), record);
        }
    }

    #[test]
    fn one_red_and_two_noop_fixer_runs_raise_the_decision() {
        let mut b = branch(vec![red(&["a::t"])]);
        // The run that produced the gate is remembered, not counted.
        strike(&mut b, "r0");
        assert_eq!(evaluate(&b), Outcome::Reset);
        strike(&mut b, "r1");
        strike(&mut b, "r1");
        assert_eq!(noop_strikes(&b), 1);
        assert_eq!(evaluate(&b), Outcome::Reset);
        strike(&mut b, "r2");
        assert_eq!(noop_strikes(&b), 2);
        let Outcome::Raise { question, .. } = evaluate(&b) else {
            panic!("expected a raise");
        };
        assert!(question.contains("3 times in a row"));
    }

    #[test]
    fn a_new_gate_entry_resets_the_noop_strikes() {
        let mut b = branch(vec![red(&["a::t"])]);
        strike(&mut b, "r0");
        strike(&mut b, "r1");
        strike(&mut b, "r2");
        b.gates.push(red(&["a::t"]));
        assert_eq!(noop_strikes(&b), 0);
        assert_eq!(evaluate(&b), Outcome::Reset);
        // The stale record is replaced, and counting starts over for the new gate.
        strike(&mut b, "r3");
        strike(&mut b, "r4");
        assert_eq!(noop_strikes(&b), 1);
    }

    #[test]
    fn noop_strikes_do_not_raise_the_decision_twice() {
        let mut b = branch(vec![red(&["a::t"])]);
        for run in ["r0", "r1", "r2"] {
            strike(&mut b, run);
        }
        let Outcome::Raise { signature, .. } = evaluate(&b) else {
            panic!("expected a raise");
        };
        b.extra.insert(SEEN_KEY.to_owned(), json!(signature));
        strike(&mut b, "r3");
        assert_eq!(evaluate(&b), Outcome::Raised);
    }

    #[test]
    fn without_test_names_the_first_failure_line_is_the_signature() {
        let entry = |n: u32| {
            json!({"verdict": "red", "failed_tests": [],
                   "failures": format!("module map row {n} too long"), "own_commits": 0})
        };
        let b = branch(vec![entry(1), entry(22), entry(333)]);
        assert!(matches!(evaluate(&b), Outcome::Raise { .. }));
        assert_eq!(
            note(&b).as_deref(),
            Some(
                "the branch gate is red 3 times in a row with the same failure: module map row # too long"
            )
        );
    }
}
