//! What the resolving agent is told, and which tools it is given.
//!
//! Two things a resolver run would otherwise spend its budget on are settled here instead of by the agent:
//! finding out WHICH files conflict and where the two sides forked (it explored the whole branch
//! diff), and running `cargo fmt` / the tests itself (the daemon formats and gates the result
//! anyway). The prompt carries the first up front and forbids the second; the tool list keeps the
//! agent to the six tools a resolution needs.

use std::path::Path;

/// The only tools a resolution run may use. Everything else in `BUILTIN_TOOLS` (Task, Workflow,
/// WebSearch, Cron*, Artifact, DesignSync, RemoteTrigger, ...) is denied for it.
pub(crate) const RESOLVER_TOOLS: &[&str] = &["Bash", "Read", "Edit", "Write", "Grep", "Glob"];

/// The `--disallowedTools` list of a resolution run: every built-in except `RESOLVER_TOOLS`.
///
/// The Claude CLI restricts by denylist (`--allowedTools` only grants permission), so "only these
/// six" is spelled as "deny the rest of the built-ins".
pub(crate) fn denied_tools() -> Vec<String> {
    crate::execution::runner::BUILTIN_TOOLS
        .iter()
        .filter(|name| !RESOLVER_TOOLS.contains(name))
        .map(|name| (*name).to_owned())
        .collect()
}

/// What git says about the conflict before the agent starts. Every part may be missing: a prompt
/// without a list of files is still a usable prompt, so a failed lookup never blocks the launch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Facts {
    /// The files the merge conflicts in, as `git diff --name-only --diff-filter=U` lists them.
    pub conflicted: Vec<String>,
    pub merge_base: Option<String>,
    pub source_tip: Option<String>,
    pub target_tip: Option<String>,
    /// The governance files the owner approved for this resolution.
    pub approved: Vec<String>,
}

/// Asks the project's repository for the facts. The merge is simulated with `git merge-tree`,
/// which writes no index and no worktree, so the conflict the daemon stages later is untouched.
pub(super) async fn gather(project_root: &str, source: &str, target: &str) -> Facts {
    let root = Path::new(project_root);
    let merge_base = git(root, &["merge-base", target, source]).await;
    let source_tip = git(root, &["rev-parse", "--verify", source]).await;
    let target_tip = git(root, &["rev-parse", "--verify", target]).await;
    // Exit status 1 is "conflicts", and `git` below answers its stdout either way.
    let merged = git(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            target,
            source,
        ],
    )
    .await;
    let conflicted = merged
        .as_deref()
        .map(conflicted_from_merge_tree)
        .unwrap_or_default();
    Facts {
        conflicted,
        merge_base: first_line(merge_base),
        source_tip: first_line(source_tip),
        target_tip: first_line(target_tip),
        approved: Vec::new(),
    }
}

fn first_line(out: Option<String>) -> Option<String> {
    out.and_then(|text| text.lines().next().map(|line| line.trim().to_owned()))
        .filter(|line| !line.is_empty())
}

/// PURE: the conflicted paths in `git merge-tree --write-tree --name-only` output — the tree id on
/// the first line, then one path per line, de-duplicated (a path appears once per stage).
fn conflicted_from_merge_tree(output: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for line in output.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if !files.iter().any(|have| have == line) {
            files.push(line.to_owned());
        }
    }
    files
}

/// Runs `git` in `root`; its stdout when it ran, whatever the exit status (`merge-tree` exits 1 on
/// a conflict), and `None` when git could not be started or wrote nothing.
async fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new("git");
    command.args(args).current_dir(root).kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

/// PURE: what the resolving agent is told.
///
/// **It describes a worktree that is already conflicted**, because it is — the daemon stages the
/// merge before the agent exists. So the instructions are "resolve and commit", never "merge", and
/// that is not a wording preference: a `git merge` from inside a session goes to the queue, and the
/// queue is what refused this merge for conflicting. An agent told to merge would circle.
///
/// The prohibitions are the ones that produce a green result nobody read. `-X ours` and its family
/// resolve every conflict instantly and correctly-looking, and half the work is gone; the reason
/// they are named individually is that "resolve it properly" does not stop an agent that is out of
/// ideas from reaching for one.
pub(super) fn resolution_prompt(
    source: &str,
    target: &str,
    facts: &Facts,
    output_tail: Option<&str>,
) -> String {
    let unknown = "(unknown — `git merge-base HEAD^1 HEAD^2` once committed, or `git log`)";
    let sha = |value: &Option<String>| value.clone().unwrap_or_else(|| "(unknown)".to_owned());
    let files = if facts.conflicted.is_empty() {
        "  (not known up front — run `git diff --name-only --diff-filter=U` once)\n".to_owned()
    } else {
        facts
            .conflicted
            .iter()
            .map(|file| format!("  - {file}\n"))
            .collect::<String>()
    };
    let (approved, refused): (Vec<String>, Vec<String>) =
        super::governance::governed(&facts.conflicted)
            .into_iter()
            .partition(|file| super::governance::is_approved(file, &facts.approved));
    let mut governed = String::new();
    if !refused.is_empty() {
        governed.push_str(&format!(
            "Governance files you CANNOT edit (a hook refuses every edit to them in this tree): \
             {}. Do not try; leave them conflicted and say so.\n\n",
            refused.join(", ")
        ));
    }
    if !approved.is_empty() {
        governed.push_str(&format!(
            "Governance files the owner approved for this resolution: {}. Resolve them like any \
             other conflicted file, with the Edit or Write tool.\n\n",
            approved.join(", ")
        ));
    }
    let base = facts
        .merge_base
        .clone()
        .unwrap_or_else(|| unknown.to_owned());
    let mut prompt = format!(
        "You are resolving a merge conflict that the version-control queue met and could not carry.\n\
         \n\
         The conflict is ALREADY STAGED in this worktree. The tree was created on {target} and \
         {source} was merged into it half-way, so the conflicting files have git's markers in them \
         right now and MERGE_HEAD is set. `git status` lists them.\n\
         \n\
         The conflicted files (`git diff --name-only --diff-filter=U`):\n\
         {files}\
         \n\
         {governed}\
         Where the two sides forked:\n\
         \n\
         - merge-base: {base}\n\
         - {target} tip: {target_tip}\n\
         - {source} tip: {source_tip}\n\
         \n\
         Work ONLY on the conflicted files above. Do not explore the whole branch diff and do not \
         read files that are not in conflict: everything outside that list already merged cleanly. \
         If you need one side's version of a file, `git show <tip>:<path>` gives it.\n\
         \n\
         What to do:\n\
         \n\
         1. Resolve every conflicted file. Read both sides and keep what each of them was doing — a \
         resolution's whole job is that neither side's work is lost.\n\
         2. `git add` what you resolved and `git commit`. Committing on top of what is staged \
         produces the merge commit by itself; you do not have to do anything special to get it.\n\
         Run `git commit` (and any `git merge`) as its own command, never chained with `&&`, `;` or \
         a pipe: the queue guard refuses a merge inside a compound line and nothing on it runs.\n\
         3. Stop. You do not land anything: once this run has finished, the daemon hands your merge \
         commit to the queue itself, and the queue decides when it is published.\n\
         \n\
         Formatting and the gate run automatically after you. Do NOT run `cargo fmt`, `cargo test`, \
         `cargo check`, `cargo build`, `cargo clippy` or any other formatter, build or test \
         yourself: it duplicates what runs next and spends your budget on nothing.\n\
         \n\
         Rules that are not negotiable:\n\
         \n\
         - Never `-X ours`, `-X theirs`, `git checkout --ours`, `git checkout --theirs`, or anything \
         else that picks a side without you having read it. A green result that chose a side on its \
         own is the failure this run exists to prevent, not a way out of it.\n\
         - Do not rebase, squash, amend the merge away, or reset. The commit must keep BOTH parents. \
         A tip with one parent is refused before anything is published, without its content being \
         read at all — because a flattened resolution is exactly what looks perfect.\n\
         - Do not merge, push, pull, or delete branches. Those go to the queue, and the queue is what \
         asked you for this.\n\
         - Never assign PATH, RUSTUP_HOME or CARGO_HOME, and do not go looking for tools. `cargo` and \
         `git` are already on PATH; an assignment to one of those variables is held for a person to \
         approve, and a resolution that stops there is one nobody gets the benefit of.\n\
         - Resolve conflict markers with the Edit tool (or Write), never with a shell heredoc, \
         `sed -i` or a script: a file edit is not a shell command and needs nobody's approval.\n\
         - Run ONE simple shell command at a time. No `&&` chains, no `;` between commands, no pipes, no `$(...)` — the classifier \
         holds compound shell, and nobody is awake to approve it: it is refused, and a resolution \
         that stops there is one nobody gets the benefit of. This costs you a few extra calls and \
         saves the whole run.\n\
         - No conflict marker (`<<<<<<<`, `=======`, `>>>>>>>`) may remain in any file when you \
         commit. After `git add` and before `git commit`, run `git diff --cached --check` as its \
         own command and fix every leftover marker it reports; the Grep tool for `<<<<<<<` across \
         the files you touched is a fine second look.\n\
         \n\
         If the two sides genuinely cannot be reconciled — contradictory intent, not merely awkward \
         — stop and say so instead of committing a guess. Leaving it for a person is a correct \
         ending for this run.\n",
        target_tip = sha(&facts.target_tip),
        source_tip = sha(&facts.source_tip),
    );
    if let Some(tail) = output_tail.map(str::trim).filter(|tail| !tail.is_empty()) {
        prompt.push_str(&format!(
            "\nGit's own account of the conflict, from when the queue met it:\n\n{tail}\n"
        ));
    }
    prompt
}

/// Most new commits a continuation prompt lists; the rest are only counted.
const MAX_LISTED_COMMITS: usize = 30;

/// What moved on the target since the resolution being continued was made.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct NewWork {
    /// `git log --oneline old..new`, newest first: only what the resolution has not seen.
    pub commits: Vec<String>,
    /// The files those commits touched.
    pub files: Vec<String>,
    /// The files the new target tip conflicts in with the resolution branch; empty when it would
    /// merge cleanly.
    pub conflicted: Vec<String>,
}

/// Asks the repository what `target` gained since `branch` (the earlier resolution) forked from it.
/// `old` is the merge base, i.e. the target tip the resolution was made against.
pub(super) async fn gather_new_work(project_root: &str, branch: &str, target: &str) -> NewWork {
    let root = Path::new(project_root);
    let Some(old) = first_line(git(root, &["merge-base", target, branch]).await) else {
        return NewWork::default();
    };
    let range = format!("{old}..{target}");
    let lines = |text: Option<String>| -> Vec<String> {
        text.unwrap_or_default()
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect()
    };
    let commits = lines(git(root, &["log", "--oneline", &range]).await);
    let files = lines(git(root, &["diff", "--name-only", &old, target]).await);
    let merged = git(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            target,
            branch,
        ],
    )
    .await;
    NewWork {
        commits,
        files,
        conflicted: merged
            .as_deref()
            .map(conflicted_from_merge_tree)
            .unwrap_or_default(),
    }
}

/// PURE: what a session is told when its worktree still holds the merge the last attempt left open.
/// Nothing new was merged: the files it had resolved stay resolved.
pub(super) fn unfinished_merge_prompt(source: &str, target: &str) -> String {
    format!(
        "Your last attempt at merging {source} into {target} stopped before the merge was \
         committed. Your session is continued in the same worktree with the merge still open and \
         your partial resolution in place: do not start over and do not redo what you resolved.\n\
         \n\
         Run `git diff --name-only --diff-filter=U` and `git diff --check` (each as its own \
         command) to see what is left, resolve those files with the Edit tool, `git add` them, \
         and `git commit`. No conflict marker (`<<<<<<<`, `=======`, `>>>>>>>`) may remain in any \
         file: run `git diff --cached --check` before the commit.\n\
         \n\
         Do not run `git merge` yourself, `cargo fmt` or the tests: the daemon formats and gates \
         the result."
    )
}

/// PURE: what a continued session over a clean worktree is told. With nothing new on the target
/// (no commits, no conflicts) it must not be told the target moved: it is shown the failure of its
/// gate, or, when there is none, asked to carry on. The second value says whether the prompt
/// already carries that failure.
pub(super) fn resumed_prompt(
    target: &str,
    work: &NewWork,
    gate_failure: Option<&str>,
) -> (String, bool) {
    if !work.commits.is_empty() || !work.conflicted.is_empty() {
        return (continuation_prompt(target, work), false);
    }
    match gate_failure {
        Some(failure) => (gate_failed_prompt(target, failure), true),
        None => (continue_work_prompt(target), false),
    }
}

/// How a resumed session with nothing new merged under it is told to finish.
const RESUME_RULES: &str = "Commit what you change. No conflict marker (`<<<<<<<`, `=======`, \
     `>>>>>>>`) may remain: after `git add`, run `git diff --cached --check` as its own command \
     before `git commit`.\n\
     \n\
     Do not run `git merge` yourself, `cargo fmt` or the tests: the daemon formats and gates the \
     result.";

/// PURE: what a session stopped before a verdict is told.
fn continue_work_prompt(target: &str) -> String {
    format!(
        "Your last attempt at this resolution into {target} ended without a verdict. Your session \
         is continued in the same worktree, and {target} has nothing new for you: continue your \
         work where you left it, without starting over. If it is already finished and committed, \
         say so and stop.\n\
         \n\
         {RESUME_RULES}"
    )
}

/// PURE: what a session whose resolution failed the verification gate is told.
fn gate_failed_prompt(target: &str, failure: &str) -> String {
    format!(
        "Your resolution into {target} failed the verification gate. Your session is continued in \
         the same worktree, and {target} has nothing new for you: fix what the gate reports, \
         keeping the rest of your resolution.\n\
         \n\
         The gate's output (its tail):\n\
         {failure}\n\
         \n\
         {RESUME_RULES}"
    )
}

/// PURE: what a CONTINUED resolution session is told. The session already holds the first
/// prompt and everything it did, so this names only the commits that arrived since and the files
/// they touched, and never repeats the whole conflict.
pub(super) fn continuation_prompt(target: &str, work: &NewWork) -> String {
    let list = |items: &[String]| -> String {
        if items.is_empty() {
            return "  (none)\n".to_owned();
        }
        items.iter().map(|item| format!("  {item}\n")).collect()
    };
    let shown = &work.commits[..work.commits.len().min(MAX_LISTED_COMMITS)];
    let more = work.commits.len() - shown.len();
    let tail = if more > 0 {
        format!("  ... and {more} more\n")
    } else {
        String::new()
    };
    let state = if work.conflicted.is_empty() {
        "They merged cleanly into your resolution: check only that the result still builds in the \
         files above, then commit if git asks for it."
            .to_owned()
    } else {
        format!(
            "The merge is ALREADY STAGED and conflicts in:\n{}Resolve only those, keeping your \
             earlier resolution everywhere else, and commit. No conflict marker (`<<<<<<<`, \
             `=======`, `>>>>>>>`) may remain: after `git add`, run `git diff --cached --check` \
             as its own command before `git commit`.",
            list(&work.conflicted)
        )
    };
    format!(
        "{target} moved while your resolution was being checked, so landing it conflicts again. \
         Your session is continued as it was: do not start over, and do not redo what you \
         resolved.\n\
         \n\
         The daemon merged the new {target} into this worktree. These commits are the only new \
         ones:\n{}{tail}\n\
         Files they touched:\n{}\n\
         {state}\n\
         \n\
         Do not run `git merge` yourself, `cargo fmt` or the tests: the daemon formats and gates \
         the result.",
        list(shown),
        list(&work.files),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            conflicted: vec!["core/src/a.rs".into(), "docs/b.md".into()],
            merge_base: Some("aaaa1111".into()),
            source_tip: Some("bbbb2222".into()),
            target_tip: Some("cccc3333".into()),
            approved: Vec::new(),
        }
    }

    #[test]
    fn the_prompt_lists_the_conflicted_files_and_the_three_shas_up_front() {
        let prompt = resolution_prompt("feat/x", "master", &facts(), None);
        for needle in [
            "core/src/a.rs",
            "docs/b.md",
            "aaaa1111",
            "bbbb2222",
            "cccc3333",
        ] {
            assert!(prompt.contains(needle), "missing {needle}: {prompt}");
        }
        let files = prompt.find("core/src/a.rs").unwrap();
        let rules = prompt.find("Rules that are not negotiable").unwrap();
        assert!(files < rules, "the facts come before the rules");
    }

    #[test]
    fn the_prompt_confines_the_agent_to_the_conflicted_files() {
        let prompt = resolution_prompt("feat/x", "master", &facts(), None);
        assert!(
            prompt.contains("Work ONLY on the conflicted files"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Do not explore the whole branch diff"),
            "{prompt}"
        );
    }

    #[test]
    fn the_prompt_says_formatting_and_the_gate_run_afterwards() {
        let prompt = resolution_prompt("feat/x", "master", &facts(), None);
        assert!(
            prompt.contains("Formatting and the gate run automatically after you"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Do NOT run `cargo fmt`, `cargo test`"),
            "{prompt}"
        );
    }

    #[test]
    fn missing_facts_degrade_to_a_command_the_agent_can_run() {
        let prompt = resolution_prompt("feat/x", "master", &Facts::default(), None);
        assert!(
            prompt.contains("git diff --name-only --diff-filter=U"),
            "{prompt}"
        );
        assert!(prompt.contains("(unknown)"), "{prompt}");
    }

    #[test]
    fn the_prompt_forbids_chaining_the_commit() {
        let prompt = resolution_prompt("feat/x", "master", &facts(), None);
        assert!(
            prompt.contains("as its own command, never chained"),
            "{prompt}"
        );
    }

    #[test]
    fn no_prompt_asks_for_the_invariant_checker() {
        // The gate runs the invariants, so a resolver run is not asked to.
        let prompt = resolution_prompt("feat/x", "master", &facts(), None);
        assert!(!prompt.contains("check_invariants"), "{prompt}");
        let work = NewWork {
            conflicted: vec!["core/src/a.rs".into()],
            ..NewWork::default()
        };
        let continued = continuation_prompt("master", &work);
        assert!(!continued.contains("check_invariants"), "{continued}");
    }

    #[test]
    fn the_prompt_forbids_leftover_conflict_markers_and_says_how_to_check() {
        let prompt = resolution_prompt("feat/x", "master", &facts(), None);
        for needle in ["<<<<<<<", "=======", ">>>>>>>", "git diff --cached --check"] {
            assert!(prompt.contains(needle), "missing {needle}: {prompt}");
        }
        let work = NewWork {
            conflicted: vec!["core/src/a.rs".into()],
            ..NewWork::default()
        };
        let continued = continuation_prompt("master", &work);
        assert!(continued.contains("<<<<<<<"), "{continued}");
        assert!(
            continued.contains("git diff --cached --check"),
            "{continued}"
        );
    }

    #[test]
    fn a_resume_with_nothing_new_is_not_told_the_target_moved() {
        let nothing = NewWork::default();

        let (interrupted, carries) = resumed_prompt("master", &nothing, None);
        assert!(!carries);
        assert!(interrupted.contains("continue your work"), "{interrupted}");

        let (failed, carries) = resumed_prompt("master", &nothing, Some("test a::b failed"));
        assert!(carries);
        assert!(failed.contains("failed the verification gate"), "{failed}");
        assert!(failed.contains("test a::b failed"), "{failed}");

        for prompt in [interrupted, failed] {
            assert!(!prompt.contains("moved"), "{prompt}");
            assert!(!prompt.contains("(none)"), "{prompt}");
            assert!(!prompt.contains("check_invariants"), "{prompt}");
            assert!(prompt.contains("git diff --cached --check"), "{prompt}");
        }
    }

    #[test]
    fn a_resume_after_new_work_on_the_target_names_it() {
        for work in [
            NewWork {
                commits: vec!["abc123 new commit".into()],
                ..NewWork::default()
            },
            NewWork {
                conflicted: vec!["core/src/a.rs".into()],
                ..NewWork::default()
            },
        ] {
            let (prompt, carries) = resumed_prompt("master", &work, Some("test a::b failed"));
            assert!(!carries);
            assert_eq!(prompt, continuation_prompt("master", &work));
        }
    }

    #[test]
    fn the_tail_still_closes_the_prompt() {
        let prompt =
            resolution_prompt("feat/x", "master", &facts(), Some("  CONFLICT (content)  "));
        assert!(prompt.ends_with("CONFLICT (content)\n"), "{prompt}");
        let bare = resolution_prompt("feat/x", "master", &facts(), Some("   "));
        assert!(!bare.contains("Git's own account"), "{bare}");
    }

    #[test]
    fn merge_tree_output_yields_each_conflicted_path_once() {
        let out = "deadbeef\ncore/src/a.rs\ncore/src/a.rs\ndocs/b.md\n\nAuto-merging x\n";
        assert_eq!(
            conflicted_from_merge_tree(out),
            vec!["core/src/a.rs", "docs/b.md"]
        );
        assert!(conflicted_from_merge_tree("deadbeef\n").is_empty());
    }

    #[test]
    fn the_resolver_keeps_six_tools_and_is_denied_the_rest() {
        let denied = denied_tools();
        for tool in RESOLVER_TOOLS {
            assert!(
                !denied.iter().any(|name| name == tool),
                "{tool} must stay allowed"
            );
        }
        for tool in [
            "Agent",
            "WebSearch",
            "Artifact",
            "DesignSync",
            "RemoteTrigger",
            "CronCreate",
        ] {
            assert!(
                denied.iter().any(|name| name == tool),
                "{tool} must be denied: {denied:?}"
            );
        }
        assert_eq!(
            denied.len() + RESOLVER_TOOLS.len(),
            crate::execution::runner::BUILTIN_TOOLS.len(),
            "every allowed tool is a built-in"
        );
    }
}
