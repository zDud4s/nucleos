# core/ module map: summary

Where things live, one line per area. The full map (one row per `.rs` file) is `core/MODULE_MAP.md`:
Grep it for the one row you need or must add, never read it whole.

Paths are under `core/src/`. `x.rs` + `x/` means `x.rs` is the parent of the files in `x/`.

## Crates

- `core/src/lib.rs`: root of the library crate `nucleos-core`; declares most modules.
- `core/crates/nucleos-base`: base modules below the library.
- `core/crates/nucleos-app` (root `src/app.rs`): top modules the library never reads (hooks, fleet, devtime, analytics, assistant, consolidate, map, presets).
- `core/crates/nucleos-http` (root `src/http_lib.rs`): the HTTP layer (`http.rs`, `http/`, `route_index/`).
- `core/crates/nucleos-daemon`: the binary (`main.rs`, `cli.rs`, `startup.rs`, `supervisor.rs`).
- `core/migrations/`: numbered SQLite migrations, DDL only.

## Transport, state, storage

- `main.rs`: startup orchestration only. `state.rs`: `AppState`, the one place cross-cutting deps join.
- `http.rs` + `http/`: axum router; the only module that knows the transport is HTTP. `auth.rs`: local token.
- `db/`, `write_pool.rs`, `backfill.rs`: database helpers, write queue, data backfills.
- `settings.rs`, `config.rs`: settings documents stored in the database.
- `daemon_client.rs`: typed client of the local API. `mcp_tools.rs`: the MCP server over it.

## Running work

- `execution.rs` + `execution/`: runs, runner (CLI wrap), admission, stop.
- `tree_job/`, `work_nodes.rs`: node trees (node prompts in `tree_job/node_run.rs`) and their store.
- `tree_journal/`, `tree_overview/`, `tree_cost/`: what a tree did and cost.
- `phase_prompt.rs`, `role_policy.rs`, `node_scope.rs`: role instructions, role table, write fence.
- `verify.rs` + `verify/`: the daemon's `verify` of a worktree.
- `task_claims.rs`, `spec_backlog/`: tickets and the spec backlog.
- `conductor/`: top-level conductor sessions.
- `automations.rs`, `repo_trigger.rs`, `resolver.rs`: rules, branch watching, merge conflicts.

## Governance

- `hooks.rs` + `hooks/`: the PreToolUse decision handler.
- `governance.rs` + `governance/`: risk classifier (`governance/classifier/`), command kinds, budgets.
- `proposals.rs`, `judge.rs`, `wip.rs`: approvals, model judge, unreviewed-work brake.
- `sandbox.rs`, `ownership.rs`: OS sandbox, who authors which file.

## Models and agents

- `engines.rs`, `engines_descriptor.rs`: the engines (claude, codex, local).
- `models.rs` + `models/`: which model answers. `quota.rs`, `price_refresh.rs`: limits and prices.
- `agents.rs`, `team.rs`, `council.rs`, `area.rs`: agent packages, departments, council, areas.
- `loadout.rs`, `tool_loadout.rs`, `capabilities.rs`: what an agent is given and needs.

## Knowledge

- `knowledge.rs` + `knowledge/`, `brief.rs`, `embed.rs`: the knowledge store and what a run is told.
- `distill.rs`, `consolidate.rs`, `memory_budget.rs`: learning from closed work, memory upkeep.
- `owner_notes.rs`, `themes.rs`, `capture.rs`: owner notes and groupings.

## Projects and workflow

- `project.rs` + `project/`: what is known about one project. `onboarding.rs`.
- `workflows.rs` + `workflows/`, `seed.rs`, `workflow_records.rs`: the workflow library and ledgers.
- `core/assets/nucleos-dev/`: the shipped workflow bundle (skills, agents, packets, scripts).

## Chats, channels, outside world

- `assistant.rs`, `assistants.rs`, `chats.rs`, `relay.rs`, `sessions.rs`: conversations.
- `channels/`: external chat channels. `voice_router.rs`, `voice_supervisor.rs`: voice.
- `integrations.rs` + `integrations/`: mail, calendar and other outside services.
- `browser.rs`, `files.rs`, `remote.rs`, `central.rs`: browser, files folder, remote access, nodes.

## Observability and operations

- `analytics.rs`, `analytics_pipeline.rs`, `token_efficiency.rs`, `devtime.rs`: metrics.
- `health.rs`, `fleet.rs`, `map.rs`: readiness, live fleet tree, project structure map.
- `sidecar.rs`, `shutdown.rs`, `relaunch.rs`: sidecar supervision, drain, restart.
