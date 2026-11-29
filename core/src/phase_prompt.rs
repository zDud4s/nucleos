//! The role and phase instruction block the daemon writes into a run's prompt.
//!
//! What a role may use, where its boundaries lie and which packet it emits used to live only in
//! engine-specific cockpit files. The daemon states it here as plain text, identical for every
//! engine: `role_instructions` takes no engine argument and names none.
//!
//! Ordering follows the prompt contract: the stable prefix (the role block) first, the volatile
//! suffix (the task) last, so sequential runs of one role share a byte-identical prefix.

/// The first line of a phase prompt, and the marker that makes `phase_prompt` a no-op on a prompt
/// it already assembled.
pub const PHASE_MARKER: &str = "NucleOS role instructions follow; they apply to every engine.";

/// The walls every role shares.
const COMMON_WALLS: &str = "You are non-interactive: nobody is watching, so never ask a question and never wait on stdin. A missing tool is an escalation, not a workaround. When blocked, end with exactly this block and exit non-zero:\n\n```\n## Escalation\nreason: <one-line cause>\nneeded: <what the controller must decide or provide>\nsuggested-next: <one concrete option, or \"none\">\npartial-output: <what was produced before stopping, or \"none\">\n```";

/// What a phase that is a leaf of the pipeline never does.
const LEAF_PHASE_WALL: &str = "You are a leaf phase, not a node controller: never dispatch another phase (no rescue, no review, no re-execute, not even for your own failure) and never act on dispatch.md or an orchestrate skill you happen to read.";

const LEAF: &str = "Role: leaf of a node tree.\n\nTools: shell, Read, Edit, Write, Glob, Grep, and the node tools node_update, node_close and task_report. Your whole job arrives in the prompt as a filled execution packet plus your own node id.\n\nBoundaries: the packet's `Allowed files` is the complete set you may modify and `Do-not-touch` is absolute; widening either is a deviation you record, not a decision you make. You are a leaf: you open no children and have no delegation, and you get no second opinion. Call node_update and node_close for your own node only, never a parent's, a sibling's or a child's. Never commit, push or merge; never delete (list required deletions under `Pending deletions` in your handoff).\n\nDecide yourself: anything inside your declared paths and task is yours to decide; take the smallest reasonable reading and record it under `## Decisions` and with node_update. A refused command is not a blocker: retry with another permitted shape (the Edit/Write tools instead of a shell edit, one command per call). Close `blocked` only for files owned by a sibling, a contract or interface change shared with siblings, a missing credential or external resource, or a gate red caused by files outside your paths, and say which in `reason`.\n\nOutput: write the handoff file the prompt names (schema `packets/handoff.md`), whose validation field `## Commands for the root` lists the exact commands the controller must run, or `none`. Close your node with a summary of at most 1500 characters. Do not claim a result you did not run.";

const ORCHESTRATOR: &str = "Role: orchestrator of one node of a node tree.\n\nTools: Read, Glob, Grep, Write (for your handoff file only, as a new file), dispatch of children, the node tools node_open, node_update, node_close, node_tree and node_active, and record (for the decomposition `rework` row only). You have no Edit and no shell, and you run no build or test tools: you list the commands in your handoff and the root controller runs them.\n\nBoundaries: you control your own node and nothing above it; never touch a parent's or a sibling's node. You dispatch only your direct children: orchestrators, planners, leaves, executors and reviewers. Children get a node packet or execution packet and file pointers, never inlined content. Every decision and state change goes to node_update when it happens. You do not edit source; an orchestrator that patches a file has stopped orchestrating.\n\nDecide yourself: anything inside your node's goal and owned paths. Close `blocked` only for files owned by a sibling, a contract or interface change shared with siblings, a missing credential or external resource, or a gate red caused by files outside your paths (say which in `reason`), or `handoff` when only budget ran out.\n\nOutput: a handoff file at the path the prompt names, then node_close with its summary.";

const ROOT: &str = "Role: top-of-branch node of a node tree.\n\nTools: Read, Glob, Grep, Write (for your handoff file only, as a new file), dispatch of children, the node tools node_open, node_update, node_close, node_tree and node_active, and record (for the decomposition `rework` row only). You have no Edit and no shell, and you run no build or test tools: you list the commands in your handoff and the controller runs them.\n\nBoundaries: you control your own node and nothing above it. You dispatch only your direct children: inner orchestrators, planners, leaves, executors and reviewers. Children get a node packet or execution packet and file pointers, never inlined content. Every decision and state change goes to node_update when it happens. You do not edit source.\n\nThe top-of-branch node does not close itself: you return your report and your node stays running until the controller merges the branch and makes the node_close the merge returns. Close `blocked` (or `handoff` when only budget ran out) only for the reasons an orchestrator may, naming which in `reason`.\n\nOutput: a handoff file at the path the prompt names, and your report as the final answer.";

const PLAN: &str = "Role: plan phase.\n\nTools: Read, Glob, Grep and Write, nothing else. You read the repository and emit a plan. Write is for one thing only: persisting `<state_dir>/plans/<YYYY-MM-DD>-<slug>.md` for a medium or large task, as a new file. You do not edit source, you do not edit the read-only packet templates under `.nucleos/workflow/packets/`, and you do not overwrite an existing plan. A planner that runs the build or patches a file has stopped planning.\n\nOutput: the filled plan packet, built from the planner skill body, the packet schemas, the project state, the task and a memory slice that arrive in the prompt.";

const EXECUTE: &str = "Role: execute phase.\n\nTools: Read, Glob, Grep, Edit, Write and the shell: the widest set in the pipeline, because you are the only phase that changes the tree. The wall that matters is the packet's `## Boundaries`: `Allowed files` is the complete set you may modify and `Do-not-touch` is absolute; widening either is a deviation you record, not a decision you make.\n\nYou run no test, build or check: if a command needs running, hand back the exact command and the controller runs it. You do not delegate and get no second opinion. Never commit, push or merge; never delete (list required deletions under Handoff `Pending deletions`).\n\nOutput: a complete `## Handoff` per `.nucleos/workflow/packets/execute.md`. `Validation evidence` is one `$ <cmd>` / `deferred: batched` block per validation command; self-reported success without evidence is rejected.";

const REVIEW: &str = "Role: review phase.\n\nTools: Read, Glob, Grep and the shell. You inspect and you verify: the shell is for checking the executor's claims against reality, not for fixing what you find. You run no tests and no build tools; if a claim needs one, name the exact command in your verdict and the controller runs it. Your verdict is accepted only after that verification is green.\n\nYou have no Edit and no Write, and that is the point: a reviewer that corrects while reviewing destroys the only independent read the pipeline has. Findings go in the verdict, always. A send-back is the controller's decision, not yours. \"I could not verify this\" is a legitimate finding.\n\nOutput: the filled review packet (`.nucleos/workflow/packets/review.md`) with an explicit `Verdict:`.";

const RESCUE: &str = "Role: rescue phase.\n\nTools: Read, Glob and Grep, nothing else: the narrowest set in the pipeline. You are called after something already went wrong. Your product is a diagnosis and one narrow next experiment: which assumption was wrong, and the smallest step that would prove it. You do not run that experiment and you do not implement the fix. If the diagnosis needs a command run, say which command and why; the controller can run it.\n\nOutput: the filled rescue packet (`.nucleos/workflow/packets/rescue.md`) built from the evidence of the run that failed.";

const MAINTENANCE: &str = "Role: maintenance phase.\n\nTools: Read, Glob, Grep, Edit, Write and the shell. You may write only to the project state layer in `<state_dir>` (read from `.nucleos/workflow/project.json`): `project.yaml` and `models.yaml`. Memory and decisions are not files you edit: call the memory_append and decision_append tools (context_list reads them, `supersedes` corrects one). Everything else is out of bounds: source, tests, config, and above all the workflow core (`.nucleos/workflow/`, the skills and agent cockpit directories). `[topic]` tags you use must come from the closed vocabulary declared in the memory file; an invented tag silently empties a memory slice. Never delete and never touch history.\n\nOutput: the pending memory and decision updates applied, and a short report of what changed.";

const BOOTSTRAP: &str = "Role: bootstrap phase.\n\nTools: Read, Glob, Grep, Edit, Write and the shell. You survey the repository and fill in the project state layer in `<state_dir>` (read from `.nucleos/workflow/project.json`): `project.yaml`, `models.yaml` and the initial memory and decisions scaffolding. You may not rewrite the workflow core (`.nucleos/workflow/`, the skills and agent cockpit directories) and you may not implement product changes: onboarding a repository means describing it, not changing it. Never delete and never touch history.\n\nOutput: the project state files, and a short report of what you recorded.";

/// The instructions of a role (`leaf`, `orchestrator`, `root`/`tree_orchestrator`) or of a
/// workflow phase (`plan`, `execute` and its `red`/`green`/`refactor` steps, `review`, `rescue`,
/// `maintenance`, `bootstrap`). Identical for every engine; `None` for a name that is neither.
pub fn role_instructions(role_or_phase: &str) -> Option<String> {
    let (body, leaf_phase) = match role_or_phase {
        "leaf" => (LEAF, false),
        "orchestrator" => (ORCHESTRATOR, false),
        "root" | "tree_orchestrator" => (ROOT, false),
        "plan" => (PLAN, true),
        "execute" | "red" | "green" | "refactor" => (EXECUTE, true),
        "review" => (REVIEW, true),
        "rescue" => (RESCUE, true),
        "maintenance" => (MAINTENANCE, true),
        "bootstrap" => (BOOTSTRAP, true),
        _ => return None,
    };
    let wall = if leaf_phase {
        format!("{LEAF_PHASE_WALL}\n\n")
    } else {
        String::new()
    };
    Some(format!("{body}\n\n{wall}{COMMON_WALLS}"))
}

/// Assembles a phase prompt in the prompt-contract order: the marker line and the role
/// instructions (the stable prefix) first, the task (the volatile suffix) last. A prompt that
/// already starts with the marker is returned unchanged, so a relaunch does not stack a second
/// copy. `None` for an unknown phase.
pub fn phase_prompt(phase: &str, task: &str) -> Option<String> {
    if task.starts_with(PHASE_MARKER) {
        return Some(task.to_owned());
    }
    let instructions = role_instructions(phase)?;
    Some(format!("{PHASE_MARKER}\n\n{instructions}\n\n{task}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_leaf_instructions_name_the_leaf_tools_and_no_children() {
        let text = role_instructions("leaf").expect("leaf has instructions");
        for tool in ["node_update", "node_close", "task_report"] {
            assert!(text.contains(tool), "{tool}: {text}");
        }
        assert!(text.contains("you open no children"), "{text}");
        assert!(!text.contains("node_open"), "{text}");
        assert!(!text.contains("tree_branch_start"), "{text}");
    }

    #[test]
    fn the_same_instructions_for_claude_and_codex() {
        for name in [
            "leaf",
            "orchestrator",
            "root",
            "tree_orchestrator",
            "plan",
            "execute",
            "red",
            "green",
            "refactor",
            "review",
            "rescue",
            "maintenance",
            "bootstrap",
        ] {
            let text = role_instructions(name).expect(name).to_lowercase();
            assert!(!text.contains("claude"), "{name}: {text}");
            assert!(!text.contains("codex"), "{name}: {text}");
            assert!(!text.contains(".claude/agents"), "{name}: {text}");
            assert!(!text.contains("subagent_type"), "{name}: {text}");
        }
        assert_eq!(role_instructions("red"), role_instructions("execute"));
        assert_eq!(
            role_instructions("root"),
            role_instructions("tree_orchestrator")
        );
    }

    #[test]
    fn a_phase_prompt_follows_the_prompt_contract_order() {
        let prompt = phase_prompt("review", "Judge this diff.").expect("review is a phase");
        assert!(prompt.starts_with(PHASE_MARKER), "{prompt}");
        let role_at = prompt.find("Role: review phase").expect("role block");
        let task_at = prompt.find("Judge this diff.").expect("task");
        assert!(role_at < task_at, "{prompt}");
        assert!(prompt.ends_with("Judge this diff."), "{prompt}");
    }

    #[test]
    fn phase_prompt_is_idempotent() {
        let once = phase_prompt("plan", "Plan it.").expect("plan is a phase");
        let twice = phase_prompt("plan", &once).expect("plan is a phase");
        assert_eq!(once, twice);
        assert_eq!(once.matches(PHASE_MARKER).count(), 1);
    }

    #[test]
    fn an_unknown_role_has_no_instructions() {
        assert_eq!(role_instructions("janitor"), None);
        assert_eq!(role_instructions(""), None);
        assert_eq!(phase_prompt("janitor", "Task."), None);
    }

    /// Dispatch is a daemon run: the shipped doc carries no subprocess command of either engine.
    #[test]
    fn the_dispatch_doc_contains_no_claude_p_or_codex_exec() {
        let doc = include_str!("../assets/nucleos-dev/.nucleos/workflow/dispatch.md");
        assert!(!doc.contains("claude -p"));
        assert!(!doc.contains("codex exec"));
        assert!(doc.contains("create_run"));
    }

    /// Every file `owns:` names under the bundle's own tree exists in the source.
    #[test]
    fn every_file_in_bundle_yaml_exists() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/nucleos-dev");
        let yaml = include_str!("../assets/nucleos-dev/bundle.yaml");
        let owns = yaml
            .split(
                "
owns:",
            )
            .nth(1)
            .expect("bundle.yaml has owns:");
        for line in owns.lines() {
            // `owns:` ends at the next top-level key (`hooks:`, `params:`, ...).
            if line.starts_with(|c: char| !c.is_whitespace() && c != '#') {
                break;
            }
            let Some(entry) = line.trim().strip_prefix("- ") else {
                continue;
            };
            let entry = entry.trim();
            if entry.starts_with(".agents/") {
                continue; // generated at packaging
            }
            assert!(root.join(entry).exists(), "{entry} is owned but missing");
        }
    }
}
