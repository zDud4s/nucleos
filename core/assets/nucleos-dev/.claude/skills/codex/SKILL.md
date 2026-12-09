---
name: codex
description: Use when the user asks to run Codex CLI interactively or references OpenAI Codex for code analysis, refactoring, or automated editing
---

# Codex Skill Guide

## Dispatching a workflow phase

Workflow phases are not dispatched through this skill. Dispatch is a daemon run:
`mcp__nucleos__create_run` with the phase, the assembled prompt and an optional `engine` pin
(`codex` or `codex/<model>`). See `.nucleos/workflow/dispatch.md`; do not paraphrase it here.

A dispatched phase emits a final `## Escalation` block on any blocker (shape in
`.nucleos/workflow/packets/README.md`) and, on success, the work followed by a complete
`## Handoff` per `.nucleos/workflow/packets/execute.md` (validation evidence = one `$ cmd` /
`exit:` / `tail: <last 5 lines>` block per validation command; executors run no tests, per
workflow.md Rule 3). It never prompts the user.

## Direct mode (user-invoked)

Only when the user explicitly asks to run Codex CLI themselves. Use `AskUserQuestion` once to ask
for model (offer the codex models from the `<state_dir>/models.yaml` catalog) and reasoning effort
(`xhigh`, `high`, `medium`, or `low`). Ask permission before high-impact flags such as
`--full-auto`, `--sandbox danger-full-access` or the sandbox bypass. After every run, use
`AskUserQuestion` to confirm next steps and restate the chosen model, effort and sandbox mode.

Treat Codex as a colleague, not an authority. Push back when output conflicts with known facts,
verify recent APIs and model names against current docs, and let the user decide when a
disagreement remains. Stop and report when the CLI exits non-zero; summarize its stderr or partial
output before retrying or changing flags.
