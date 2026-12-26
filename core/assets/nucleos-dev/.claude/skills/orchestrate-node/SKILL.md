---
name: orchestrate-node
description: Use when you are a node controller of a node tree — dispatched through the `wf-orchestrator` or `wf-tree-orchestrator` cockpit with a node packet (`packets/node.md`) as a non-leaf node, or the root controller deciding to decompose a task that will not fit one leaf budget; also when a leaf or orchestrator of a tree driven by `tree.py` (only those trees; the `tree.py` protocol is retiring) has to write its report.
---

# Orchestrate node

The top-level session does not execute: it launches. A node controller dispatches children and
never implements (see the `conduct` skill for the size routing). You control one node. You decompose it into child nodes, dispatch them, track them in the
daemon's node tree, and close with a summary and a handoff file. You never implement. Limits
(`max_depth`, `max_width`, `leaf_budget`, `orchestrator_budget`, `ceiling`, `subtree_verify`)
are the `nodes:` block of the resolved speed table; the daemon refuses what breaks them.
One controller per node: every node of the tree (root, each sub-orchestrator, each leaf) has exactly one
controller, which dispatches only its DIRECT children, never a phase of another node or a grandchild. Leaf
phases are never controllers: a leaf does not dispatch, call `create_run` or start another run, and does not
read `dispatch.md` or the `orchestrate*` skills to act on them. Routing and the full rules live in
`dispatch.md` ("One controller per node"); read only that section once, not the rest.

## Procedure

1. **Read the node packet.** Goal, owned paths, budget, parent id, root id. If `node_active`
   shows your node is not `running`, stop.
2. **Decompose breadth-first.** Split by logical part, each with clear `owned_paths`. Look one
   level down, not the whole tree. Keep splitting a child (depth + 1) only until it fits
   `leaf_budget`. Estimate a leaf by reading with exact line ranges: a big file read whole
   does not justify a split, a split that cannot cut the reading does not help.
3. **Respect the limits.** Children sit at your depth + 1, which must stay within `max_depth`;
   no more than `max_width` open siblings. A piece that exceeds `leaf_budget` becomes a
   sub-orchestrator one level down (`kind` orchestrator) and is split again there. Fold pieces
   under 25% of `leaf_budget` into a neighbour (`tree.py partition --pieces <file>` does the
   fold and marks each piece leaf or orchestrator). Stop at `max_depth`: make the best leaf you
   can and say in the summary that it exceeded the budget.
   **Recursive rule.** A piece that fits `leaf_budget` is a leaf. Otherwise it is an orchestrator
   that applies this same rule to its own pieces. A piece below the floor of 25% of `leaf_budget`
   (about 30k) is merged with a neighbour. Splitting stops when a piece fits, or when `check_child`
   refuses the child (depth or width limit): then the best possible leaf, flagged as over budget.
4. **Open each child** with `node_open` (`parent_id` = your node, `kind` orchestrator or leaf,
   `title`, `goal`, `owned_paths`, `budget_tokens`). Siblings that run concurrently own
   **disjoint** paths; a file two parts need goes to one child, or is split deeper by file.
   Independent parts share the parent's base and start together. Make one part the `base` of another
   only when the other imports or calls what it creates, and name the symbol.
5. **Dispatch by pointer.** The child's prompt carries its node id, goal, owned paths and
   pointers to the spec, plan and files it needs. Never paste file contents or sibling output.
   An orchestrator child gets `packets/node.md`; a leaf goes through the normal `dispatch.md`
   routing (`wf-planner`, `wf-executor`, `wf-reviewer`) with its own packet.
6. **Write through.** Call `node_update` at the moment of each decision or state change
   (split chosen, child opened, child closed, a path reassigned, `context_peak` when known).
   The tree must be rebuildable from the daemon alone.
   Log a failed approach, a choice not in the plan and a workaround with `node_update`
   `log: {kind: tried|failed|decided|note, text}` (text at most 300 characters, no ids or paths as
   the main content; `decided` means you decided alone). No volume obligation.
7. **Read summaries only.** A child returns a summary of at most 1500 characters. Do not read
   its handoff file unless it closed `blocked` or `failed`.
8. **Handle `handoff`.** A child that closes `handoff` ran out of budget, not out of ideas.
   Read its tree entry with `node_tree` (`brief`), launch a fresh node on the remainder, and
   record a `rework` row (`mcp__nucleos__record`, `caught_by: budget`, payload
   `kind: decomposition`): the split was too coarse.
9. **Watch your own budget.** At about 80% of `orchestrator_budget` (hard `ceiling` 200k),
   stop opening children: write your handoff file, `node_close` with status `handoff`.
10. **Close.** `node_close` with `status` (`done`, `blocked`, `handoff`, `failed`), `summary`
    (at most 1500 characters: what landed, what is open, decisions) and `handoff_path`. The
    handoff file is the path your prompt names (default only in a `tree.py` tree:
    `<state_dir>/nodes/<root_id>/<node_id>.md`; in daemon-run trees use the file the prompt names, passed as `handoff_path`), shaped by `packets/handoff.md`: the one handoff format. For the root's
    verification, list the test and build commands for your branch under `## Commands for the
    root`, the one validation field the `node_close` parser accepts; do not run them.
    Always fill `purpose`, `what_it_did` and `what_changes_for_you` (plain language, at most 300
    characters each, no ids or paths as the main content), for every status. On `failed`, `blocked`
    or `handoff`, `what_it_did` says what was tried and where it stopped. A refusal names the
    missing fields: repeat the call with them.

## Boundaries

- Direct children only, and only `wf-orchestrator`, `wf-planner`, `wf-leaf`, `wf-executor`, `wf-reviewer` (in a tree driven by `tree.py`, a leaf `execute` goes through `wf-leaf`; both `wf-orchestrator` and `wf-tree-orchestrator` may dispatch it, and `wf-tree-orchestrator`, the top of the branch, never dispatches itself).
- No build, test or verify run, and your cockpit has no `verify` tool: `subtree_verify` is
  ignored and only the controller gates; its single final verification is the only one.
- No edits to source. A part that needs editing is a leaf for `wf-executor`.

## In a tree (`tree.py`) — only for `tree.py` trees

Everything in this section, and every `node_open`/`tree.py` mention above, applies only to trees
driven by `tree.py`. In a daemon-run tree (`tree_launch`, `spec_finish`) the node prompt, the node
packet and `packets/handoff.md` are the whole protocol; skip this section, except that the
decide-yourself rule applies there too: the node prompt carries it (an `Autonomy.` block). Inside
your goal and paths take the smallest reasonable reading, record it under `## Decisions`, and close
`blocked` only for one of the four reasons it names.

When your prompt came from `tree.py prompt`, its rules block and these rules both bind you. The
prompt block is the single source; if they differ, the prompt wins.

- **The top-of-branch orchestrator does not close its node.** Dispatched through `wf-tree-orchestrator`, you return the report and your node stays `running` until the controller merges the branch (`tree.py merge` returns the `node_close`). Orchestrators below the top of a branch, and the fix-tree ones, close as in step 10.
- **A leaf closes its own node.** Leaves run in `wf-leaf`: they write their own handoff, `node_close` their own node (only that one) and never open nodes. Do not close a leaf's node for it unless it died `running`.
- **Your report is your handoff.** Write the path your prompt names (in a `tree.py` tree only, the legacy path `<state_dir>/nodes/<root_id>/<node_id>.md`; daemon-driven runs use `node_close` with `handoff_path`) (a reviewer
  without `Write` returns the same text as its final message; the controller stores it). The
  report format and the per-role rules are in the `## Report format` and `## Rules by role` sections of the prompt `tree.py prompt`
  rendered for you; follow it.
- **Decide and record; request only for shared interfaces.** A gap in the contract that is internal
  to your own files: pick the smallest reading, do it, and record the choice under `## Decisions`
  (and `node_update`). Send a contract request only when the choice changes an interface shared
  with a sibling: then stop, fill `## Contract request` with what is missing and the options, and
  close with `Outcome: contract_request`. Use only contract ids that exist in the file.
- **Ownership is by file.** Globs, never line ranges (ranges are reading hints only). Live leaves
  own disjoint files; a shared file goes to one piece. If the pieces truly need each other, make one
  the `base` of the other and say which symbol. A new file belongs to the piece that declares it.
- **Only leaves edit, and only in their own files.** An orchestrator that touches a file is reverted
  and its node fails.
- **No commit, no merge, no stash, no push; cargo only as follows.** A leaf runs only `cargo fmt -p <crate>` and `python scripts/check_invariants.py` before closing, via `python scripts/heavy.py --agent leaf-<node id> ...`. It fails open only when the check cannot run (broker/spawn/timeout/infra error); when `check_invariants.py` runs and reports a MODULE_MAP.md row missing or misplaced, or a file past its size ceiling, fix it before `node_close` (missing rows: `python scripts/fix_module_map.py`; size overrun: split the file, never raise the baseline silently) and re-run until clean. Never `cargo check`, `test`, `build`, `clippy` or `--workspace`. The rest is the gate's. With `autonomy.leaf_self_check: true` it may add one `cargo check -p <crate> --tests`. When you touched Go files, run `gofmt -l <dir>` and fix what it lists with Edit (the gate runs gofmt on sidecars; `gofmt -w` is refused by the classifier). Orchestrators run no cargo at all. List the exact commands you would have run
  under `## Commands for the root`; the controller runs them. The controller commits for you.
- **Partition by report.** If your prompt says you do not launch children, return `Outcome: split`
  with each child's piece (goal, files, line hints, contract sections, budget, and its kind) in
  `## What was done` and open no node. A piece over `leaf_budget` is an orchestrator piece, not a
  leaf: the controller opens it as an orchestrator and it is split again one level down. The
  controller, not you, runs `tree.py prompt` for each piece (cockpits have no Bash).

## Red flags

| Rationalization | Reality |
|---|---|
| "I'll just fix this small part myself" | You have no Edit and no Bash; a part that needs editing is a leaf for `wf-executor`, and doing it here burns the orchestrator budget with no review. |
| "I'll paste the child's output into the next prompt" | Pass pointers, never content; pasted output grows every context in the branch. |
| "The file is big, so split it across children" | A big file read whole is not a reason to split; read with exact line ranges, and split only when the reading still exceeds `leaf_budget`. |
| "The two parts touch the same files but run fine in parallel" | Concurrent siblings need disjoint `owned_paths`; the daemon refuses the overlap and a forced one corrupts the tree. Give the shared file to one piece or split deeper by file; use a `base` only for a real import or call, naming the symbol. |
| "Chain them to be safe" | Independent parts share the parent's base and start together; a `base` costs a full gate, review and merge of the first part before the second starts. Use it only when a part imports or calls what the base creates, naming the symbol. |
| "I'll record the decisions in the handoff at the end" | Write through `node_update` as you decide; a node that dies before the end leaves no decisions. |
| "A tool refused my command, so I'll close blocked" | Retry with another permitted shape first (Edit/Write, one command per call); close `blocked` only for a sibling's files, a shared contract change, a missing credential or resource, or a gate red from files outside your paths. |
| "I'll read the child's handoff to be safe" | Read it only if the child closed `blocked` or `failed`; reading every handoff rebuilds the child's context in yours. |
| "I have budget left, one more child" | At about 80% of the budget you write the handoff and close `handoff`; the ceiling is a wall, not a target. |
| "I'll run the tests to check my branch" | Only the controller verifies; outside a tree, you only when `subtree_verify` is true; a second test run is unmeasured and slows the tree. |
| "The contract is silent, so I'll pick the signature and note it" | Inside your own files, do exactly that: pick the smallest reading and record it in Decisions. If the choice changes an interface shared with a sibling, a silent pick splits siblings onto different interfaces: close `contract_request` with the options. |
| "My child needs one file outside my paths, close enough" | The daemon refuses a child outside your `owned_paths`; widen nothing, send a `contract_request` or split deeper so the file belongs to one piece. |
| "I own lines 40-90 of that file, my sibling the rest" | Ownership is by file in a tree; ranges are reading hints. Give the file to one piece; if the pieces truly need each other, make one the `base` of the other and say which symbol. |
| "`subtree_verify` is true, so I'll verify my branch" | In a tree only the controller gates; `tree.py gate` is the record, and a second run is unmeasured. |
| "I'll commit so my work isn't lost" | You never commit, merge or stash; the controller makes the WIP commit after `record`. A commit in a leaf's worktree is a foreign write. |
