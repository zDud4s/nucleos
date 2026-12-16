---
title: Leaf rules
description: What a tree leaf is told, and why; diagnoses and measurements behind the rule text.
---

# Leaf rules: what a tree leaf is told, and why

This page records the diagnoses and measurements that the leaf rule text depends on. The rule text itself
lives in the bundle (`core/assets/nucleos-dev/`): agents-block.md, the wf-leaf and
wf-executor cockpits, the executor and orchestrate-node skills, and the node packet.

## The single leaf cargo rule

A leaf runs only `cargo fmt -p <crate>` (the rewriting form, never `--check`) and
`python scripts/check_invariants.py`, both through `python scripts/heavy.py --agent leaf-<node id> ...`.
They fail open only when the check cannot run (broker, spawn, timeout, infra). A reported MODULE_MAP row
or per-file ceiling failure is fixed before `node_close` and re-run until clean (`python
scripts/fix_module_map.py`; split an oversize file, never raise the baseline). Never `cargo check`,
`test`, `build`, `clippy` or `--workspace`. With `autonomy.leaf_self_check: true` one `cargo check -p
<crate> --tests` is added. Go: `gofmt -l <dir>` and fix with Edit (`gofmt -w` is refused by the classifier).

## Why leaves did not run `cargo fmt`

27% of the tree-gate reds since 2026-11-05 were `core: fmt`. Causes found, in order of weight:

1. **The rule a leaf read forbade it.** Before commit `cac9609a1` (2026-11-11), wf-leaf.md said "You run no
   tests, builds or checks" with no formatting exception. The only exception sat in
   the orchestrate-node skill (lines 81-82), which a leaf is told never to act on. A leaf that obeyed its own
   cockpit never formatted.
2. **The owner's global rule** ("no subagent runs cargo", 2026-10-05) is loaded by the child CLIs too, and
   the owner is the only one who may change it (the builder never edits the owner's global CLAUDE.md).
3. **The hook.** The form `cargo fmt -p <crate>` is admitted only by the leaf self-check classifier
   (the leaf_self_check module of the governance classifier); before it existed a leaf's cargo command was refused.
4. The gate formats all of `core`, so a leaf's `cargo fmt -p` does not protect against drift from other
   crates. That part is the daemon's autofmt fallback, which fixes a fmt-only red before it
   spends a fix.

Result: the agent was told not to, then allowed to, with the rule spelled five different ways. The rule is
now one text, repeated verbatim in every file a leaf reads, and the daemon fallback no longer depends on
the agent. Whether leaves now format reliably is measured after delivery (fmt-only reds per branch).

## Gate reds that are only fmt or only invariants

No gate red should be only `core: fmt` or only the module_map / ceiling invariants. The rules make the
leaf run both fixers before `node_close` (rule above). The daemon half (autofmt on `node_close`) is
the daemon's autofmt module. Only a measurement after delivery shows whether such reds are gone.

## What a leaf reads on entry

A leaf does not read the workflow or dispatch documents or the core AGENTS.md (257 KB, about 65k tokens when this was
measured; the file is now small but still not needed). For the module map it reads
core/MODULE_MAP_SUMMARY.md (about 4 KB) and Greps core/MODULE_MAP.md (about 386 KB, never whole). A leaf
that does not fit its budget closes `handoff` and lists the work left; it is never told to split the rest.
Orchestrators read only the "One controller per node" section of `dispatch.md`.

## Resume

AGENTS.md says never run the interactive `claude --resume` (it opens the trust dialog and blocks a headless
session) and to ask the daemon (`POST /conductor/resume`). The daemon itself resumes an interrupted tree
node's session headless with `-p --resume <session_id>` when the transcript is under 50% of the leaf budget.
Both statements are in agents-block.md.

## The leaf's initial context

The initial context is now read from `GET /analytics/context-fit?days=N`, field `criteria.initial_context`.
The numbers below predate that reading: they were measured with the standalone `scripts/leaf_initial_context.py`
(first `assistant` usage of a leaf run: input + cache creation + cache read tokens). Before (2026-10-29 to
2026-11-10): n=489, median **35 050** tokens. After wave 4 (since 2026-11-11T06:00Z): n=34, median **38 075**
(+8.6%). The target is at most 24 535 (-30%): **not met**, and this page cannot claim it.

What a leaf is given, by size (bytes of text the leaf sees): agents-block.md about 5.6 KB (always loaded),
wf-leaf.md 6.1 KB, the executor skill 7.9 KB, the node prompt, the packet, plus the harness's own system
prompt, tool schemas and skill listing. The bundle text a leaf reads is about 20 KB, roughly 5k tokens, so
even deleting all of it would give 14% of 35k. The 30% cut needs other levers, none of them rule text:

- skill/agent listing and tool schemas the child CLI loads (disable skills a leaf never uses; a leaf cockpit
  of 9 tools is already minimal);
- the memory slice and inherited files the node prompt carries (the daemon's node_run module, owned by the
  tree-engine sibling);
- the 4 KB module-map summary replacing the old read of `core/AGENTS.md` (the reading-rule change; its effect
  is in the post-delivery numbers, not in the +8.6% above, which mostly predates it).

This change adds about 0.4 KB to what a leaf reads (the reading rule in agents-block.md and
the node packet), net zero tokens within noise. It does not move this number. **Only measurable after
delivery:** seven days after the new bundle version is materialized, call
`GET /analytics/context-fit?days=7` and record `criteria.initial_context` here: `median` and `leaves`. It is
the median over the leaf nodes whose context-fit card was computed (or recomputed) in those days, one value
per node (its first run's), so its `leaves` is not the n above, which counts runs. If that median is still
above 24 535, the next step is the cockpit and skill-listing levers above, owned by the tree-engine sibling.

## The headless rule at the top of CLAUDE.md and AGENTS.md

`AGENTS.md`: the rule is line 3 of agents-block.md, inside the managed block the daemon writes at the top
of the project's `AGENTS.md`. A project receives it only when a bundle version containing it is packaged
(`--workflow-package nucleos-dev <new version>`; a version is written once) and materialized. The
`AGENTS.md` of a worktree made before that still has the old block; it is gitignored and not edited by hand.
The marker text is `You are a headless node of a tree`, exactly the opening of the daemon's node prompt.

CLAUDE.md: no bundle writes it (the daemon manages only the `AGENTS.md` block, see the bootstrap skill),
and it is gitignored, so no committed file can carry the rule. The owner's CLAUDE.md in the main checkout
has the rule but conditions it on `You are the agent for NucleOS tree node `, which does not match
the prompt a node actually gets today. The owner must change that marker to `You are a headless node of a tree`.

## One dialect for skills and cockpits

- The `tree.py` protocol text (`node_open`, handoff files under the project state directory's nodes folder) must be marked "only in a
  `tree.py` tree" in the skills and cockpits a daemon tree materializes. The owner's session did this in
  the orchestrate-node skill, wf-orchestrator.md, wf-tree-orchestrator.md and wf-leaf.md.
- `wf-leaf` has `task_report`, and its description admits dispatch by the conductor for a small task
  (consistent with the conduct skill). `wf-orchestrator` and `wf-tree-orchestrator` have no `verify` or
  `verify_status`.
- `node_close` accepts the report `node_prompt` asks for (the handoff packet, validation field
  `## Commands for the root`).
