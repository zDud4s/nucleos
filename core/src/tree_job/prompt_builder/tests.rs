//! Golden tests of the prompt builder, one per launch kind, and the rule that no other module
//! composes a tree prompt. The expected strings were taken from the code the builder replaced.

use std::path::{Path, PathBuf};

use super::*;
use crate::tree_job::node_run::{node_prompt_with_spec, report_format, with_headless_preamble};

const PREAMBLE: &str = "You are a headless node of a tree: ignore conductor routing, `manual:`, `/compact` and `wait_advice`; this prompt and your cockpit are your instructions.";

const SESSION_KEPT: &str = "Your session is continued as it was: the node packet and everything you did are already in it, so do not start over.";

fn build(role: Role, kind: LaunchKind, body: Body<'_>) -> BuiltPrompt {
    build_node_prompt(PromptCtx::new(role, kind, body))
}

fn expected_node(kind: &str, report_file: Option<&Path>) -> String {
    let leaf = kind == "leaf";
    let job_line = if leaf {
        ""
    } else {
        " Its tree job id is job-1: when you call tree_branch_start, pass `id` = job-1 (the tree job id, not a node id) and `node_id` = node-1."
    };
    let size_rule = if leaf {
        LEAF_TOO_LARGE
    } else {
        "If the work is too large for this node, split it with the tree_branch_start tool (a leaf run cannot open children with node_open; an orchestrator opens only its own)."
    };
    let report_where = match report_file {
        Some(path) => format!(
            "Write the handoff file at `{}` with the Write tool (the daemon allows exactly that path; it is outside your worktree, so nothing of it is committed) and pass the same absolute path as handoff_path.",
            path.display()
        ),
        None => "Write the handoff file as `.nucleos-report.md` in your worktree (your current directory; the daemon keeps it out of git, so do not commit it) and pass its absolute path as handoff_path.".to_owned(),
    };
    let report = report_format("node-1", "root-1", report_file);
    let ticket_rules = if leaf {
        TICKET_RULES.replace(CLAIM_TICKET, CLAIM_TICKET_LEAF)
    } else {
        TICKET_RULES.to_owned()
    };
    let red_rule = if leaf {
        format!("\n\n{RED_EXPECTED_RULE}")
    } else {
        String::new()
    };
    let reading = if leaf {
        LEAF_READING_RULES
    } else {
        ORCHESTRATOR_READING_RULES
    };
    let role_block = crate::phase_prompt::role_instructions(kind)
        .map(|text| format!("\n\n{text}"))
        .unwrap_or_default();
    let autonomy = crate::tree_job::autonomy_rules::autonomy_block(None);
    format!(
        "{PREAMBLE}\n\nYou are the agent for NucleOS tree node node-1.{job_line} {size_rule} Finish by writing a handoff file and calling `node_close({{id: \"node-1\", status, summary, handoff_path: \"<the report file you wrote>\"}})`. {report_where}\n\n{DONE_RULES}\n\n{report}\n\n{ticket_rules}\n\n{FORMAT_RULES}{red_rule}\n\n{reading}{role_block}\n\n{autonomy}\n\nDo the task."
    )
}

fn node_body<'a>(task: &'a str, report_file: Option<&'a Path>) -> Body<'a> {
    Body::Node {
        node_id: "node-1",
        root_id: "root-1",
        tree_job_id: "job-1",
        task,
        report_file,
        spec_path: None,
    }
}

#[test]
fn initial_node_prompt_is_unchanged() {
    let report = PathBuf::from("/nodes/node-1.md");
    for (role, kind) in [(Role::Leaf, "leaf"), (Role::Orchestrator, "orchestrator")] {
        for report_file in [None, Some(report.as_path())] {
            let built = build(
                role,
                LaunchKind::Initial,
                node_body("Do the task.", report_file),
            );
            assert_eq!(built.text, expected_node(kind, report_file), "{kind}");
            assert_eq!(
                node_prompt_with_spec(
                    "node-1",
                    "root-1",
                    "job-1",
                    kind,
                    "Do the task.",
                    report_file,
                    None
                ),
                built.text
            );
        }
    }
}

#[test]
fn relaunch_returns_a_stored_prompt_as_is() {
    let stored = format!("{PREAMBLE}\n\nstored");
    let node = build(Role::Leaf, LaunchKind::Relaunch, node_body(&stored, None));
    assert_eq!(node.text, stored);
    let short = build(
        Role::Unknown,
        LaunchKind::Relaunch,
        Body::Headless { message: &stored },
    );
    assert_eq!(short.text, stored);
    assert_eq!(
        with_headless_preamble("Continue."),
        format!("{PREAMBLE}\n\nContinue.")
    );
    assert!(is_built(&stored));
    assert!(!is_built("stored"));
}

#[test]
fn relaunch_compositions_are_unchanged() {
    let kind = LaunchKind::Relaunch;
    let kept = build(
        Role::Unknown,
        kind,
        Body::SessionKept {
            suffix: "\n\nFix it.\n",
        },
    );
    assert_eq!(kept.text, format!("{SESSION_KEPT}\n\nFix it."));
    let appended = build(
        Role::Unknown,
        kind,
        Body::Appended {
            stored: "stored",
            suffix: "\n\nmore",
        },
    );
    assert_eq!(appended.text, "stored\n\nmore");
    let owner = build(
        Role::Unknown,
        kind,
        Body::OwnerSays {
            stored: "stored",
            text: "go on",
        },
    );
    assert_eq!(owner.text, "stored\n\nThe owner says: go on");
    let nested = build(
        Role::Orchestrator,
        LaunchKind::Initial,
        Body::Nested {
            preamble: "first",
            prompt: "task",
        },
    );
    assert_eq!(nested.text, "first\n\ntask");
    let merge = "Merge `feature/x` into your branch first, so it carries that work. ";
    assert_eq!(
        suffix(kind, format!("\n\nlanded. {merge}")),
        format!("\n\nlanded. {merge}")
    );
}

#[test]
fn decision_answer_prompt_is_unchanged() {
    let built = build(
        Role::Unknown,
        LaunchKind::DecisionAnswer,
        Body::Answered {
            stored: "stored",
            question: "which?",
            answer: "that",
        },
    );
    assert_eq!(
        built.text,
        "stored\n\nYou asked the owner: which?\nThe owner answered: that"
    );
}

#[test]
fn root_prompt_is_unchanged() {
    let built = build(
        Role::Root,
        LaunchKind::Initial,
        Body::Root {
            goal: "Ship it.",
            root_node_id: "root-1",
            job_id: "job-1",
        },
    );
    let protocol = crate::tree_job::root::ROOT_PROTOCOL;
    let autonomy = crate::tree_job::autonomy_rules::autonomy_block(
        crate::tree_job::autonomy_rules::spec_path_from_goal("Ship it.").as_deref(),
    );
    let expected = format!(
        "{PREAMBLE}\n\nShip it.\n\n{protocol}\n\n{TICKET_RULES}\n\n{FORMAT_RULES}\n\n{ORCHESTRATOR_READING_RULES}\n\n{autonomy}\n\nYour Node ID and your Root ID are both root-1. The tree job id is job-1: pass it as `id` to `tree_branch_start` (not your Node ID), with your Node ID as `node_id`."
    );
    assert_eq!(built.text, expected);
}

#[test]
fn escalation_prompts_are_unchanged() {
    let text = crate::tree_job::auto_default::decision_prompt(
        "Ship it.",
        "node-1",
        "red",
        "Which way?",
        None,
        "",
    );
    let spec = crate::tree_job::autonomy_rules::spec_line(None);
    let expected = format!(
        "{PREAMBLE}\n\nYou are the orchestrator of a NucleOS tree, deciding for the owner. Standing mandate: develop this spec until it is done.\n\nTree goal: Ship it.\n{spec}\nNode: node-1\nBranch state: red\n\nQuestion the tree is stuck on:\nWhich way?\n\nAnswer from the spec and repo state. Do not edit anything. Reply with the answer only: a short, concrete instruction for the node, no preamble. Only reply OWNER (the single word, then one line saying why) if the answer would change the spec's scope, needs an irreversible outward action, or edits a governance file (nucleos.tests.yaml, scripts/gates.sh, core/Cargo.toml, a bundle skill). A prerequisite that lives on a sibling branch that has not landed is not the owner's: tell the node to wait for that branch, not to reimplement it. Tests red outside the node's diff are pre-existing: tell it to continue."
    );
    assert_eq!(text, expected);
    assert_eq!(
        suffix(LaunchKind::Escalation, "\n\ndiagnose".to_owned()),
        "\n\ndiagnose"
    );
}

#[test]
fn fix_suffix_is_unchanged() {
    assert_eq!(
        crate::tree_job::fix_prompt::fix_suffix("FAIL core: tests"),
        "\n\nThe gate failed on your branch with these findings:\nFAIL core: tests\n\nFix them, then finish the node again."
    );
    assert_eq!(
        crate::tree_job::fix_prompt::fix_suffix("FAIL core: fmt"),
        "\n\nThe gate failed on your branch with these findings:\nFAIL core: fmt\n\nThe formatter failed: run `cargo fmt -p nucleos-core` (or the crate of the files you changed) from the worktree root \u{2014} do not format by hand and do not run bare `rustfmt` \u{2014} then finish the node again."
    );
}

#[test]
fn red_and_stopped_rescue_suffixes_are_unchanged() {
    assert_eq!(
        crate::tree_job::rescue::red_suffix("\n\nfix"),
        "\n\nfix\n\nThis is the last automatic rescue run before the owner is asked: the gate stayed red after the automatic fixes, so look for the root cause rather than patching the last finding."
    );
    let stopped = "\n\nYour previous run ended failed. This is an automatic rescue run before the owner is asked: find what stopped you, fix the cause and finish the node again.";
    assert_eq!(
        crate::tree_job::rescue::stopped_suffix("failed", None),
        stopped
    );
    assert_eq!(
        crate::tree_job::rescue::stopped_suffix("failed", Some("left off here")),
        format!("{stopped}\n\nYour last handoff said:\nleft off here")
    );
}

#[test]
fn wrap_suffix_is_unchanged() {
    let text = crate::conductor::continuation::with_handoff("", "/h.md");
    assert_eq!(
        suffix(LaunchKind::Wrap, text),
        "\n\nContinue from the handoff at /h.md."
    );
}

#[test]
fn resolver_suffix_is_unchanged() {
    assert_eq!(
        crate::tree_job::merge_recovery::resolve_suffix("main", "conflict in a.rs"),
        "\n\nYour branch conflicts with `main`, and no conflict resolver took it. This is a resolve-conflict run: in your worktree merge `main` into your branch, resolve every conflict keeping the intent of both sides, make sure the code still builds, commit, and finish the node again so the branch is gated and merged. Run `git merge` and `git commit` each as its own command, never chained with `&&`, `;` or a pipe: the queue guard refuses a merge inside a compound line and nothing on that line runs. What the queue said:\nconflict in a.rs"
    );
}

#[test]
fn verify_wake_prompt_is_unchanged() {
    let ticket = serde_json::json!({});
    let rendered = crate::verify::render::render(&ticket);
    assert_eq!(
        crate::execution::runs::verify_wake::verdict_prompt(7, &ticket, "the task"),
        format!(
            "Verification ticket 7 finished.\n\nThis note comes from the daemon that launched this session: it is the verdict of the verification you asked for, and it does not change your task.\n\n{rendered}\nThe task you were working on:\nthe task"
        )
    );
}

#[test]
fn final_fix_suffix_passes_through_unchanged() {
    let text = "\n\nThe final verify of the integrated tip of this tree is red: x";
    let built = build(
        Role::Unknown,
        LaunchKind::FinalFix,
        Body::Text(text.to_owned()),
    );
    assert_eq!(built.text, text);
    assert_eq!(built.blocks, vec![BlockId::FinalVerifyRed]);
}

#[test]
fn model_and_engine_never_change_the_text() {
    let plain = build(Role::Leaf, LaunchKind::Initial, node_body("t", None));
    let mut ctx = PromptCtx::new(Role::Leaf, LaunchKind::Initial, node_body("t", None));
    ctx.model = Some("a-model-nobody-knows");
    ctx.engine = Some("an-engine");
    assert_eq!(build_node_prompt(ctx), plain);
}

#[test]
fn blocks_and_version_are_listed_in_order_and_serialize() {
    let built = build(Role::Leaf, LaunchKind::Initial, node_body("t", None));
    assert_eq!(built.harness_version, HARNESS_VERSION);
    assert_eq!(
        built.blocks.first(),
        Some(&BlockId::Preamble),
        "{:?}",
        built.blocks
    );
    for block in [
        BlockId::NodeIdentity,
        BlockId::DoneRules,
        BlockId::ReportFormat,
        BlockId::TicketRules,
        BlockId::FormatRules,
        BlockId::RedExpected,
        BlockId::LeafReading,
        BlockId::Autonomy,
    ] {
        assert!(
            built.blocks.contains(&block),
            "{block:?}: {:?}",
            built.blocks
        );
    }
    assert!(!built.blocks.contains(&BlockId::OrchestratorReading));
    let json = serde_json::to_string(&built.blocks).expect("blocks serialize");
    assert!(
        json.starts_with("[\"preamble\",\"node_identity\""),
        "{json}"
    );
    let back: Vec<BlockId> = serde_json::from_str(&json).expect("blocks deserialize");
    assert_eq!(back, built.blocks);
}

/// The production lines of a source file: comments, test-only imports and the inline test module at
/// the end are left out.
fn production_lines(source: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut test_only = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        if trimmed == "#[cfg(test)]" {
            test_only = true;
            continue;
        }
        if test_only {
            if trimmed.starts_with("#[") {
                continue;
            }
            test_only = false;
            let item = trimmed
                .trim_start_matches("pub(crate) ")
                .trim_start_matches("pub(super) ");
            if item.starts_with("mod ") && item.ends_with('{') {
                break;
            }
            if item.starts_with("use ") {
                continue;
            }
        }
        lines.push(line);
    }
    lines
}

fn rust_sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && name != "tests" {
                rust_sources(&path, found);
            }
        } else if name.ends_with(".rs") && !name.contains("tests") && !name.contains("e2e") {
            found.push(path);
        }
    }
}

/// Architecture: the preamble, and so a tree prompt, is composed only by the builder.
///
/// Declared exception: `push/real.rs` `fix_prompt` builds the push repair prompt, which is not a
/// tree run and does not use the preamble.
#[test]
fn only_the_builder_uses_the_headless_preamble() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    rust_sources(&core.join("src"), &mut sources);
    rust_sources(&core.join("..").join("crates"), &mut sources);
    assert!(sources.len() > 100, "the scan found {}", sources.len());

    let builder = core.join("src").join("tree_job").join("prompt_builder.rs");
    let offenders: Vec<String> = sources
        .iter()
        .filter(|path| **path != builder)
        .filter(|path| {
            let source = std::fs::read_to_string(path).unwrap_or_default();
            production_lines(&source).iter().any(|line| {
                line.contains("HEADLESS_PREAMBLE") || line.contains("headless node of a tree")
            })
        })
        .map(|path| path.display().to_string())
        .collect();
    assert!(offenders.is_empty(), "{offenders:?}");
}
