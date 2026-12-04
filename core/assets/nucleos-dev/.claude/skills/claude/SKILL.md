---
name: claude
description: "Pointer skill: workflow phases are dispatched as daemon runs (`create_run`), not through this skill. Also for ad-hoc delegation to a second Claude context when a task needs an independent read."
---

# Claude Skill Guide

## Dispatching a workflow phase

Dispatch is a daemon run: `mcp__nucleos__create_run` with the phase, the prompt assembled by
`assemble_prompt.py`, and an optional `engine` pin. The mechanics, the walls, the timeout
convention and the error table live in `.nucleos/workflow/dispatch.md`; follow it and do not
paraphrase it here. There is nothing tool-specific left for a controller to do per engine.

- **Non-interactive invariant.** A dispatched phase never prompts the user. The controller is
  the only place user-facing questions live.
- **One-controller-per-node invariant** (dispatch.md, "One controller per node"). A dispatched
  phase never dispatches another phase, never calls `create_run`, and never acts on
  `dispatch.md` or an `orchestrate*` skill it happens to read. The one exception is a
  daemon-launched sub-orchestrator node (`orchestrate_node`): it dispatches only its direct
  children, per the `orchestrate-node` skill. Any other phase's only move when blocked is the
  `## Escalation` block.

## Direct mode (user-driven)

The user asked for a second Claude context: an independent read, a plan reviewed by someone who
did not write it, a large area summarised without spending this window on it.

Use the Task tool. Pick `subagent_type` by the job (`Explore` for read-only search,
`general-purpose` otherwise) and offer models from the `claude` catalog in `<state_dir>/models.yaml`.
Say what you dispatched and why before you do it. Do not delegate work you can do directly: a
subagent costs a whole context window to set up and returns only text.

Treat the answer as a colleague's, not an authority's: it has its own cutoffs and did not see this
conversation. When it conflicts with something you verified, investigate before accepting it, and
when the disagreement is real, put both readings to the user.
