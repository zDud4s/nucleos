# Dispatch mechanism

Shared rules for any controller (currently the orchestrator) that dispatches workflow phases as daemon runs. The pipeline itself lives in the `orchestrate` skill (`.claude/skills/orchestrate/SKILL.md` for Claude, `.agents/skills/orchestrate/SKILL.md` for Codex); everything here is the mechanical layer underneath it. `<state_dir>` and `<bundle_dir>` are read from `.nucleos/workflow/project.json` (see `workflow.md`, "Layer model").

## Discovery path

"Discovery path" (referenced throughout the skills) resolves a `<name>` skill body per runtime:

- **Claude controller:** `.claude/skills/<name>/SKILL.md`.
- **Codex controller:** `.agents/skills/<name>/SKILL.md` **in this repository first**, and only `~/.agents/skills/<name>/SKILL.md` if the repository has no copy.

Repo-local first is the point: `~/.agents/skills/` is shared by every project on the machine, while the workflow is versioned per repository, so a global-only path would hand a Codex controller whatever another project left there. `.agents/skills/` is the mirror generated from `.claude/skills/`, so repo-local first is exactly "the contract this repository declares"; the global copy is only a fallback.

## Dispatch contract

Every phase (`plan`, `execute`, `review`, `rescue`, `maintenance`, `bootstrap`, `red`, `green`, `refactor`, `run_pipeline.synthesize`) is dispatched the same way: one daemon run, created with `mcp__nucleos__create_run`. There is no other mode: no subprocess, no in-process subagent, no inline execution of a configured phase.

1. Build a standalone prompt packet for the phase with `python <bundle_dir>/scripts/assemble_prompt.py`. It contains the `<phase>` skill instructions (the phase-to-skill map is one-to-one, see "The phase skill, and the skill that is not one"), the current objective, the required repo context and the packet schema from `.nucleos/workflow/packets/`. The script writes the archive under `<state_dir>/prompts/` and prints the dispatch text that points at it; the archive path is the prompt content you send. Do not retype, re-abridge or "tighten" it.
2. Call `mcp__nucleos__create_run` with:
   - `phase`: one of `plan|execute|review|rescue|maintenance|bootstrap|red|green|refactor`;
   - the prompt (the dispatch text from step 1);
   - `engine` (optional): `"<runner>"` or `"<runner>/<model>"`. It is a HARD pin with no fallback. Omit it to let the project's `workflow.engine.<phase>` setting decide, and failing that the daemon's router. Pass it only when you have a reason to pin (an explicit user choice, or a planner-selected model);
   - `parent_run_id` (optional): defaults to the caller's run.
3. Wait for the run. Poll `mcp__nucleos__get_run` (status, result) or use `wait_advice`; there is no `wait_run` tool. The run's output is its `result`.
4. Record the dispatch's metric row (`mcp__nucleos__record`, kind `metric`) with the archive manifest's values (`<archive>.manifest.json`, written by `assemble_prompt.py`) and the tokens, engine and status that `get_run` reports. Tokens come from the run record, never from scraping output.
5. If the pinned engine is unavailable, the run fails: STOP and tell the user to fix the engine or the `workflow.engine.<phase>` setting. Never fall back to the current session's model and never execute a configured phase in the controller's own context.

The runs are gated like every daemon run. `plan`, `review`, `rescue` are read-only on every engine: the daemon's gate enforces a per-phase tool wall on every engine (`plan` reads and writes its plan file only, `review` reads and runs the shell, `rescue` only reads), and Codex additionally gets a read-only sandbox. Write-capable phases (`execute`, `red`, `green`, `refactor`, `maintenance`, `bootstrap`) are bounded by the packet's `## Boundaries` and the daemon's gate. Say exactly that when reporting a write-capable phase, rather than implying it ran more walled than that.

The optional `parallel_execute` wave is disabled by default and does not alter this dispatch contract. When enabled it runs GREEN only, through `<bundle_dir>/scripts/wave_engine.py`, sequenced by the orchestrate-tdd skill's `## Parallel GREEN wave`: the engine owns each worker's cwd, timeout, evidence gate and metric row.

## Non-interactive invariant

A dispatched run has no interactive channel to the user. The user only sees output AFTER the run completes. Dispatched phases therefore MUST:

- Never prompt the user. No "yes/no", no "confirm", no "press enter".
- Emit a final, self-contained answer (success or structured failure, see "Escalation output format" below) and finish.

The controller is the only place where user-facing questions live. If a dispatched phase needs human input mid-task, it must terminate with an escalation block; the controller then surfaces it to the user and decides what to do.

## One controller per node

**If you are reading this file as a dispatched leaf phase, stop applying it and go back to your packet.** This document is a controller's contract. Every node of a task tree (the root, each sub-orchestrator, each leaf) has exactly one controller. A node dispatches only its DIRECT children: never a phase of another node, never a grandchild. The root's controller is the session the user is talking to.

Leaf phases (`plan`, `execute`, `review`, `rescue`, `bootstrap`, `maintenance`, `red`, `green`, `refactor`; each a daemon run) are never controllers, regardless of what they can reach on disk. A leaf MUST NOT:

- dispatch another phase, for any reason including its own failure;
- call `create_run` or start any other run or session, for a "second opinion" or otherwise;
- read `.nucleos/workflow/dispatch.md`, the `orchestrate*` skills, or another phase's skill and act on them.

A sub-orchestrator may be a daemon-launched run (skill `orchestrate-node`) and may dispatch only its direct children. Its phase name for model routing is `orchestrate_node`.

In a tree driven by `tree.py` there are two more roles. The top-of-branch orchestrator (same walls as a sub-orchestrator; its node is not closed by itself, it stays `running` until the branch merges), routing phase `tree_orchestrate`. A leaf `execute` (routing phase `tree_leaf`) is the one leaf with `node_update` and `node_close`, usable on **its own node only**. Reviewers get no `node_close`; they return their report as text and the controller stores it.

When a leaf fails, is blocked, or thinks the task needs rescuing, its only move is to emit the `## Escalation` block below and finish as failed. The controller of its node decides what happens next; that decision is not delegable downward.

This needs stating because it is reachable by accident: `AGENTS.md` and `CLAUDE.md` point every agent at `.nucleos/workflow/workflow.md`, so an executor doing ordinary orientation reads its way into a controller's instructions and finds "on failure, dispatch rescue" written as if addressed to it. It is not. A dispatched executor that follows that line spawns a phase the controller never asked for, outside its timeout, unrecorded, and visible to the user as an unexplained run.

## Node tree

The work tree lives in the daemon, not in any session's context: MCP tools `mcp__nucleos__node_open`, `node_update`, `node_close`, `node_tree`, `node_active`.

- **Write-through.** Record each decision and state change with `node_update` when it happens, not at the end.
- **Node contract.** Input: `node_id`, goal, `owned_paths`, budget, inherited limits, and POINTERS (never content) to the parent plan (schema `packets/node.md`). Output: `node_close` with a summary of at most 1500 chars, plus the full handoff file at `<state_dir>/nodes/<root_id>/<node_id>.md` (schema `packets/handoff.md`).
- **The parent never reads a child's handoff file** unless the summary status is `blocked` or `failed`.
- **Budget.** At ~80% of its budget (absolute ceiling 200k) a node stops, writes its handoff and closes with status `handoff`. The parent relaunches a fresh node from daemon state. A sub-orchestrator never rotates its own context; it is replaced.
- **Ownership.** Siblings with overlapping `owned_paths` never run concurrently; the daemon refuses the second.
- **Tree engine.** A task run as a tree keeps its manifest, budget, ownership checks and gate log in `<bundle_dir>/scripts/tree.py`; the cycle is in the `orchestrate` skill ("Large tasks: run a node tree") and only the controller calls it.
- **Sub-orchestrators.** A sub-orchestrator may be a daemon-launched run (`create_run`) given the same node packet; it is the only kind of node that may call `create_run`, and only for its direct children.

## The phase skill, and the skill that is not one

Each phase has exactly one skill, named after the phase:

| Phase | Skill |
|---|---|
| `plan` | `planner` |
| `execute` | `executor` |
| `review` | `reviewer` |
| `rescue` | `rescue` |
| `maintenance` | `maintenance` |
| `bootstrap` | `bootstrap` |
| `run_pipeline.synthesize` | `synthesizer` |

`claude` and `codex` are **not** phase skills. They are named after tools and are now only short pointers to this dispatch path; a dispatched phase needs none of it. The executor has its own skill.

**Never put the `claude`/`codex` skill body into a dispatched prompt.**

## Escalation output format

When a dispatched phase cannot proceed (ambiguous packet, missing context, blocked by environment, needs a decision), it MUST emit this block as its final output and finish as failed:

```
## Escalation
reason: <one-line cause>
needed: <what the user / orchestrator must decide or provide>
suggested-next: <one concrete option, or "none">
partial-output: <what was produced before stopping, or "none">
```

The controller treats a failed run whose result carries an `## Escalation` block as a structured failure (not a crash) and routes it to the user with the four fields verbatim. A failed run with no `## Escalation` block = treat as crash / sandbox / tooling failure.

## Dispatch rules

A run does not inherit the controller's session. Do not send bare instructions like "Use the planner skill." The prompt is the archive `assemble_prompt.py` wrote: skill instructions, task context and packet schema in one file, and the dispatch text names that exact path, so the bytes the phase reads and the bytes recorded are the same bytes.

**Timeout convention.** Every phase run has a wall-clock ceiling: `<phase>.timeout_seconds` from `<state_dir>/models.yaml`, default 600s for `plan` / `review` / `maintenance` / `rescue` / `bootstrap` and 1800s for `execute`. A run that exceeds it is treated as a freeze (see the error table). Raise `<phase>.timeout_seconds` if a task genuinely needs longer.

**Evidence handoff.** Before accepting an `execute` Handoff, from any engine, the controller MUST run `python <bundle_dir>/scripts/evidence_gate.py <filled packet>` and require success. No hook stands behind it on any engine: this controller check is the whole mechanism.

**Plan pin.** When the planner persisted its plan under `<state_dir>/plans/`, the controller hashes that file's raw bytes (`sha256sum <path>`) at the moment it accepts the plan and proceeds to execute, and keeps the path and hash for the review dispatch. The reviewer copies both, verbatim, into `Plan path:` and `Plan sha256:`; with no persisted plan both are `none`. The hash is taken by the controller, never the reviewer: a reviewer that hashed the file itself would pin whatever the plan had become, which is the one thing the pin exists to catch.

**Review handoff.** Before accepting a `review` verdict -- any verdict, from any engine -- the controller MUST pipe the filled review packet into `python <bundle_dir>/scripts/review_gate.py` (it reads stdin) and require exit 0. The gate can refuse but never approve: exit 0 means the packet does not contradict itself, not that the review was good. On non-zero the verdict is NOT recorded. A refusal that the plan has moved since approval is never retried -- the execution under review implemented a plan that no longer exists, so STOP and report the gate's output. Any other refusal (approve beside its own findings, a missing `Limitations:`, an unfilled or malformed packet) re-dispatches `review` once with the gate's stderr appended; a second non-zero exit STOPs and reports. No hook stands behind this gate on any engine, so this controller check is the whole mechanism. Per `workflow.md` Rule 6, the verdict is also accepted only once the final verify is green.

**Walls.** Read-only phases (`plan`, `review`, `rescue`) are walled by the daemon's gate per phase on every engine (Codex also gets a read-only sandbox), which is what makes a reviewer independent and a rescue a diagnosis. Write-capable phases (`execute`, `red`, `green`, `refactor`, `maintenance`, `bootstrap`) are bounded by the packet's `## Boundaries` and the daemon's gate. There is exactly one list of each, here.

## Interactive cockpits (optional)

Interactive Claude sessions may still use the `wf-*` cockpits (`.claude/agents/wf-<phase>.md`) as sub-agents through the Task tool. This is optional, interactive-only and not a dispatch path: a controller dispatching a phase calls `create_run`. The cockpits stay until a later release.

| Phase | `subagent_type` |
|---|---|
| `plan` | `wf-planner` |
| `execute` | `wf-executor` |
| `review` | `wf-reviewer` |
| `rescue` | `wf-rescue` |
| `maintenance` | `wf-maintenance` |
| `bootstrap` | `wf-bootstrap` |
| `run_pipeline.synthesize` | `wf-synthesizer` |
| `tree_leaf` | `wf-leaf` |
| `tree_orchestrate` | `wf-tree-orchestrator` |
| `orchestrate_node` | `wf-orchestrator` |

The walls of a dispatched phase are the daemon's role walls and the read-only phases above, never a cockpit. In an interactive session, do not use `general-purpose` for a phase either.

## Cache-stable prompt layout

When assembling a dispatched-phase prompt, order the sections so that content shared across sequential phases of the same task forms a byte-identical prefix, maximizing Anthropic prompt-cache hits (5-min TTL). The order and the per-phase allowed sections are data in `.nucleos/workflow/prompt-contract.yaml`.

**Stable prefix** (same across phases of one task — order matters):

1. Phase skill body (from discovery path)
2. Packet schema (from `.nucleos/workflow/packets/`)
3. `project.yaml` header fields

**Volatile suffix** (changes per phase or per dispatch):

4. Task / current objective
5. Memory slice (filtered by planner tags)
6. Prior-phase artifacts (Handoff output, reviewer findings, etc.)

Sequential phases of the same task MUST emit a byte-identical prefix; volatile content goes at the end.

## Resume rule

Resuming is a new `create_run` for the same phase, with the previous run's output referenced in the prompt (its `get_run` result, or the path of the handoff it wrote) as a prior-phase artifact in the volatile suffix. There is no session to continue: the new run starts fresh from its archive. A review send-back (which must edit files) is a new write-capable `execute` run, never a continuation of the reviewer's run.

## Dispatch error table

Errors raised by the dispatch mechanism itself, before any phase logic runs. Pipeline-specific errors (planner output shape, Handoff completeness, reviewer verdicts) live in the orchestrate skill.

| Situation | Action |
|---|---|
| `<state_dir>/models.yaml` or `project.yaml` missing, before bootstrap | Run bootstrap as a daemon run (`create_run`, phase `bootstrap`) with no `engine` pin (orchestrate, "Pre-flight checks"): bootstrap writes both files, so there is no configured engine to read yet. |
| `<state_dir>/models.yaml` still missing after bootstrap | STOP — tell the user bootstrap did not write it, and show its Handoff |
| `project_name` in `project.yaml` is `unknown` after bootstrap | STOP — tell user to run bootstrap skill |
| `executor` skill missing from the controller's discovery path | STOP — tell the user the workflow bundle is not materialized in this checkout. Do NOT substitute the `claude`/`codex` pointer skills: they are not the executor's instructions. |
| Pinned engine unavailable (the run fails to start, or ends failed for that reason) | STOP — tell user to fix the engine or `workflow.engine.<phase>` / `<state_dir>/models.yaml`. Never execute in-context as fallback. |
| Run exceeded `<phase>.timeout_seconds` | Treat as freeze. `get_run` shows its state; cancel it via the daemon, dispatch rescue with timeout context, report to user, stop. Never auto-retry the same run — fix the timeout or the upstream cause first. |
| Failed run with `## Escalation` block | Structured escalation. Surface the four fields to the user verbatim; do not retry the phase blindly. |
| Failed run without `## Escalation` block | Treat as crash / sandbox / tooling failure. Follow the per-phase error policy. |
| Run finished with an empty result | Treat as silent failure. Report to user and stop — do not assume success. |
| `auto_select.enabled: true` but `## Selected models` block missing in planner output | STOP — "invalid planner output: Selected models block missing" |
| `auto_select.enabled: true` but `## Selected models` block malformed | STOP — "invalid planner output: Selected models block malformed: <phase or 'header'>" |
| Planner-selected tool not locally available | STOP — "auto-selected tool unavailable: <tool> for phase <phase>; fix via `<state_dir>/models.yaml` fallback or install the tool". Never silently fall back to `models.yaml`. |
