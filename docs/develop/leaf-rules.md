---
title: Leaf rules
description: What a tree leaf is told, and why; diagnoses and measurements behind the rule text.
---

# Leaf rules: what a tree leaf is told, and why

Spec: `2026-11-09-arvores-autonomia-design` (sections C, S; criteria 12, 15, 25). This page records the
diagnoses and measurements that the rule text depends on. The rule text itself lives in the bundle
(`core/assets/nucleos-dev/`): `agents-block.md`, `.claude/agents/wf-leaf.md`, `wf-executor.md`,
`.claude/skills/executor/SKILL.md`, `.claude/skills/orchestrate-node/SKILL.md`,
`.nucleos/workflow/packets/node.md`.

## The single leaf cargo rule (C2, S1)

A leaf runs only `cargo fmt -p <crate>` (the rewriting form, never `--check`) and
`python scripts/check_invariants.py`, both through `python scripts/heavy.py --agent leaf-<node id> ...`.
They fail open only when the check cannot run (broker, spawn, timeout, infra). A reported MODULE_MAP row
or per-file ceiling failure is fixed before `node_close` and re-run until clean (`python
scripts/fix_module_map.py`; split an oversize file, never raise the baseline). Never `cargo check`,
`test`, `build`, `clippy` or `--workspace`. With `autonomy.leaf_self_check: true` one `cargo check -p
<crate> --tests` is added. Go: `gofmt -l <dir>` and fix with Edit (`gofmt -w` is refused by the classifier).

## S1 diagnosis: why leaves did not run `cargo fmt`

27% of the tree-gate reds since 2026-11-05 were `core: fmt`. Causes found, in order of weight:

1. **The rule a leaf read forbade it.** Before commit `cac9609a1` (2026-11-11), `wf-leaf.md` said "You run no
   tests, builds or checks" (Rule 3) with no formatting exception. The only exception sat in
   `orchestrate-node/SKILL.md:81-82`, which a leaf is told never to act on. A leaf that obeyed its own
   cockpit never formatted.
2. **The owner's global rule** ("no subagent runs cargo", 2026-10-05) is loaded by the child CLIs too, and
   the owner is the only one who may change it (the builder never edits `~/.claude/CLAUDE.md`).
3. **The hook.** The form `cargo fmt -p <crate>` is admitted only by the leaf self-check classifier
   (`governance/classifier/leaf_self_check.rs`); before it existed a leaf's cargo command was refused.
4. The gate formats all of `core`, so a leaf's `cargo fmt -p` does not protect against drift from other
   crates. That part is the daemon's `tree_job/autofmt.rs` fallback, which fixes a fmt-only red before it
   spends a fix.

Result: the agent was told not to, then allowed to, with the rule spelled five different ways. The rule is
now one text, repeated verbatim in every file a leaf reads, and the daemon fallback no longer depends on
the agent. Whether leaves now format reliably is measured after delivery (fmt-only reds per branch).

## AC15 (rules half)

No gate red should be only `core: fmt` or only the module_map / ceiling invariants. The rules make the
leaf run both fixers before `node_close` (rule above). The daemon half (autofmt on `node_close`) is
`tree_job/autofmt.rs`. Only a measurement after delivery shows whether such reds are gone.

## C5: what a leaf reads on entry

A leaf does not read `workflow.md`, `dispatch.md` or `core/AGENTS.md` (257 KB, about 65k tokens at the time of
the spec; the file is now small but still not needed). For the module map it reads
`core/MODULE_MAP_SUMMARY.md` (about 4 KB) and Greps `core/MODULE_MAP.md` (about 386 KB, never whole). A leaf
that does not fit its budget closes `handoff` and lists the work left; it is never told to split the rest.
Orchestrators read only the "One controller per node" section of `dispatch.md`.

## AC5 (text half): resume

AGENTS.md says never run the interactive `claude --resume` (it opens the trust dialog and blocks a headless
session) and to ask the daemon (`POST /conductor/resume`). The daemon itself resumes an interrupted tree
node's session headless with `-p --resume <session_id>` when the transcript is under 50% of the leaf budget.
Both statements are in `agents-block.md`.

## AC12: the leaf's initial context

Measured with `scripts/leaf_initial_context.py` (first `assistant` usage of a leaf run: input + cache
creation + cache read tokens). Before (2026-10-29 to 2026-11-10): n=489, median **35 050** tokens. After wave 4
(since 2026-11-11T06:00Z): n=34, median **38 075** (+8.6%). The target is at most 24 535 (-30%): **not met**,
and this page cannot claim it.

What a leaf is given, by size (bytes of text the leaf sees): `agents-block.md` about 5.6 KB (always loaded),
`wf-leaf.md` 6.1 KB, `executor/SKILL.md` 7.9 KB, the node prompt, the packet, plus the harness's own system
prompt, tool schemas and skill listing. The bundle text a leaf reads is about 20 KB, roughly 5k tokens, so
even deleting all of it would give 14% of 35k. The 30% cut needs other levers, none of them rule text:

- skill/agent listing and tool schemas the child CLI loads (disable skills a leaf never uses; a leaf cockpit
  of 9 tools is already minimal);
- the memory slice and inherited files the node prompt carries (`tree_job/node_run.rs`, sibling tree-engine);
- the 4 KB module-map summary replacing the old read of `core/AGENTS.md` (the C5 change; its effect is in the
  post-delivery numbers, not in the +8.6% above, which mostly predates it).

This change adds about 0.4 KB to what a leaf reads (the C5 reading rule in `agents-block.md` and
`packets/node.md`), net zero tokens within noise. It does not move AC12. **Only measurable after delivery:**
re-run `python scripts/leaf_initial_context.py` seven days after the new bundle version is materialized and
record both medians here and in the spec. If that is still above -30%, the next step is the cockpit and
skill-listing levers above, owned by the tree-engine sibling.

## C1: the headless rule at the top of CLAUDE.md and AGENTS.md

`AGENTS.md`: the rule is line 3 of `agents-block.md`, inside the managed block the daemon writes at the top
of the project's `AGENTS.md`. A project receives it only when a bundle version containing it is packaged
(`--workflow-package nucleos-dev <new version>`; a version is written once) and materialized. The
`AGENTS.md` of a worktree made before that still has the old block; it is gitignored and not edited by hand.
The marker text is `You are a headless node of a tree`, exactly the opening of the daemon's node prompt.

`CLAUDE.md`: no bundle writes it (the daemon manages only the `AGENTS.md` block, see `bootstrap/SKILL.md`),
and it is gitignored, so no committed file can carry the rule. The owner's `CLAUDE.md` in the main checkout
has the rule but conditions it on `You are the agent for NucleOS tree node `, which does not match
the prompt a node actually gets today. The owner must change that marker to `You are a headless node of a tree`.

## AC25 / C6 / C8: one dialect

- `tree.py` protocol text (`node_open`, handoff under `<state_dir>/nodes/`) must be marked "only in a `tree.py`
  tree" in the skills and cockpits a daemon tree materializes. `orchestrate-node/SKILL.md` section "In a tree"
  and `wf-leaf.md` already do. **Still open** (the edit needed owner approval, see the node report):
  `orchestrate-node/SKILL.md` lines 13 and 57, `wf-orchestrator.md` and `wf-tree-orchestrator.md` ("normally
  `<state_dir>/nodes/...`"), and `wf-leaf.md` ("the `tree.py` default is ...").
- `wf-leaf` has `task_report`, and its description admits dispatch by the conductor for a small task
  (consistent with `conduct/SKILL.md`). `wf-orchestrator` and `wf-tree-orchestrator` have no `verify` or
  `verify_status`.
- `node_close` accepts the report `node_prompt` asks for (`packets/handoff.md`, validation field
  `## Commands for the root`).
