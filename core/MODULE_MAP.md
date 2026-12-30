## Module map — the structural invariant

Every `.rs` file under `core/src` and `core/crates/*/src` has one row below; the Rust test `the_module_map_matches_the_files_on_disk` and `python scripts/check_invariants.py` keep this table in sync with the files on disk.


**One file per concern; no module mixes HTTP transport with domain logic.** This is the load-bearing
structural rule. Every current file maps 1:1 to the design's module map and it MUST stay that way — this table is
the contract, not a snapshot.

| File | Responsibility |
|---|---|
| `accounts/adapters/fake.rs` | A scripted adapter for tests: no real provider, a `FAKE_HOME` locator and canned login lines. |
| `accounts/adapters/mod.rs` | Account adapter lookups (`adapter_for`, `pooled_engines`) read from `engines/adapters` `REGISTRY`; the `fake` adapter is built only for tests and the `testkit` feature. Provider literals live only under `accounts/adapters/`. |
| `accounts/choose.rs` | `choose_account` and its `Decision`/`Reason`/`Score` vocabulary. A pure function; the skeleton always answers `Default`. |
| `accounts/inter.rs` | Engines left without headroom across the pool. |
| `accounts/launch_chat.rs` | The pick and the after-turn bookkeeping for a chat turn. |
| `accounts/launch_run.rs` | The pick and the after-run bookkeeping for a run launch. |
| `accounts/login.rs` | The guided login state machine (`Logins`). Not available in the skeleton. |
| `accounts/login/notty.rs` | Production-only resolution of the no-TTY login executable: `NUCLEOS_<PROGRAM>_BIN` override or a PATH lookup, and a clear "CLI not found" error. Used by `process.rs`, so the state-machine tests keep their scripted spawner. |
| `accounts/login/process.rs` | The login process I/O of the no-TTY path: spawns the CLI with piped stdio, merges stdout and stderr into ANSI-free lines, keeps stdin open for a pasted code. |
| `accounts/mod.rs` | The LLM account pool: several logins per provider, picked per chat turn or run launch. Declares the submodules and the shared ids (`AccountId`, `AccountChoice`, `AccountPick`). |
| `accounts/pool.rs` | `PoolState`, the daemon's in-memory view of the accounts, their usage and live sessions, plus reservations released on drop. An empty pool makes every pick the default. |
| `accounts/provider.rs` | The `ProviderAdapter` trait: how one provider is logged into, launched with an account's credentials and how its failures are classified. |
| `accounts/settings.rs` | `AccountPoolDoc`, the machine settings document `account_pool.yaml` for the pool's knobs. |
| `accounts/startup.rs` | Daemon start and the fan-out after any account change. |
| `accounts/store.rs` | The `accounts` table (migration 0274): list, insert, rename, state changes. |
| `accounts/switch.rs` | `switch_cost`: what moving a session to another account would cost. |
| `accounts/token.rs` | A token account's credential: the pasted Claude subscription token, kept only in the OS credential store (an in-process map under `cfg(test)` and the `testkit` feature). |
| `accounts/usage.rs` | The usage feed that fills the pool's per-account windows from the quota sidecar. |
| `accounts/watch.rs` | The auth watch: notices a credential that changed or went away. |
| `agent_report/mod.rs` | Guard for the router's `runs` surface: checks that the router still discriminates between models and, when it does not, drops `runs` back from apply to shadow and zeroes `ab_fraction`. Called after each agent outcome; fails open. |
| `agents.rs` | Agent packages: the versioned, file-based source of the factory agents; module root, each submodule has exactly one owner. |
| `agents/capabilities.rs` | Capability translation: turns the closed capability list into the `ToolPolicy`, Claude tool names, Codex sandbox and local `ToolBox` set a launch hands each engine. |
| `agents/harness.rs` | Claude Code agent files generated from the installed agent packages: `<claude_home>/agents/<name>.md`, highest version of each name winning; ownership of a file is decided by a record of written hashes, never by the marker comment, so a hand-edited file is left alone. |
| `agents/install.rs` | Installs the packages embedded in the binary into the agents home (`~/.nucleos/agents/<name>/<version>/`) and syncs the `source = 'package'` catalog rows; an installed version is immutable, per-package failures are collected, never fatal. |
| `agents/launch.rs` | Decides how a catalogue agent launches: eligible engines, caller or agent pin, prompt and required answer shape. Never touches the network; hands the narrowed runners back for the router. |
| `agents/output.rs` | The shape an agent's answer must have and the deterministic check of it: `output.md` is both sent to the model and parsed into the validator's spec. |
| `agents/package.rs` | The agent package format and its reader: `<name>/<version>/` with `agent.md` (frontmatter + prompt body), `output.md` and the `knowledge/` files the frontmatter names. |
| `agents/prefix.rs` | The Codex prefix of an agent package, generated to a file per agent: the stable prompt prefix, the sandbox and web-search switch (through the capability translation, never a second table) and the capabilities Codex cannot enforce. |
| `agents/prompt.rs` | Assembles a catalogue agent's prompt from the most stable layer to the most volatile (body, injected knowledge, on-demand index, ...) so the provider's prompt cache keeps the longest prefix. |
| `analytics.rs` | Parent of `analytics/`. Trends over the daemon's own history for the analytics page: daily series over a 7/30/90-day UTC window (cost, tokens, gate outcomes, merges, costliest sessions) plus the quota history, computed on request from one read of `runs`. |
| `analytics/accounts.rs` | The `accounts` block of the analytics report: token and cost totals `GROUP BY account_id` over the window, from `runs` (measured cost) and from `devtime_messages` joined to `devtime_files.account_id` (no cost), kept apart; a NULL account is its own group. Opaque ids only. |
| `analytics/cost.rs` | The cost block of the analytics page: per-day cost by project (global, eight at most plus `__other__`) or by mode (project), measured and time-estimated apart, the judge as its own last key bucketed by the verdict's own day. |
| `analytics/delivered.rs` | The delivered block: succeeded merges per day by `finished_at` and the window's median minutes from run start to merge (`median_of`); a merge with no run is landed but not timed. |
| `analytics/devtime.rs` | The development-time block of the analytics page: daily series of the owner's own sessions, waste, turn ratios, data quality, tokens per model and the findings page. Never summed with run cost. |
| `analytics/devtime/actions.rs` | The automatic actions' reads and writes behind `/analytics/devtime/actions*`: the pairs with their mode and promotion report, the shadow decisions page (opaque cursor, closed fields only), the human verdict mark and the owner's promotion to live (refused unless the report is ready). |
| `analytics/devtime/agent_effectiveness.rs` | Metric 10 of the devtime overview: the window's agent attempts folded per agent type — outcome, the rule engine's verification verdict, time, role from the rules globs — with no session or agent id. No SQL. |
| `analytics/devtime/metrics.rs` | Avoidable fraction and flow efficiency per week / project / aggregate with case count and confidence, and first-pass success by model × subagent type × effort from the gate verdict (`devtime_attempt_marks.verified`, never self-reported). Descriptive: sorted by name, never ranked. |
| `analytics/devtime/tasks.rs` | Task boundaries of a session, inferred without an LLM, with owner join/split/rename corrections and per-task metrics. Keeps short owner labels only, never message text. |
| `analytics/devtime/tool_failures.rs` | Metric 7 of the devtime overview: attempts folded into the failure rate by error class and by tool/program, programs redacted to name and subcommand. No SQL. |
| `analytics/devtime/turn_efficiency.rs` | Metric 9 of the devtime overview: the window's turn stats folded per call class, and the slow turns no rule explains (`unexplained::pick_unexplained`), with no session id. No SQL. |
| `analytics/devtime_findings_machine.rs` | The `machine` filter of `devtime/findings`: `is_foreign` says whether the id names another machine, whose findings list is empty (individual findings are not replicated) while the rules stay. Reads only the machine id. |
| `analytics/quota.rs` | Reads `quota_history` (migration 0199) as one series per provider window, points by time ascending, plus where the recorded history begins. |
| `analytics/sessions.rs` | The one read of finished runs an analytics request makes, and what is derived from it in Rust: each run priced (`time_approx_usd` when it reported no cost), token sessions (the four-column sibling of `session_totals`) and the costliest sessions. |
| `analytics_pipeline.rs` | Parent of `analytics_pipeline/`. Pipeline and autopilot health for the analytics page: one report per scope and 7/30/90-day window, each block computed apart so one failure does not blank the rest. |
| `analytics_pipeline/autopilot.rs` | Metric 9, the autopilot: classifier agreement per `action_class` across projects (`shadow_decisions` through `runs`, `AGREE_CASE`), the judge's latency, tokens, cost and agreement with a person (`judge_verdicts`), and refused actions by status (`proposals`), all over the window by `created_at`. |
| `analytics_pipeline/gate.rs` | The gate block over `verify_runs`: pass rate, first try against retry, daily duration, most often red groups, flaky snapshot, cache hit rate and bypass ratio. |
| `analytics_pipeline/jobs.rs` | Metric 8, the jobs: outcomes, completion rate and duration over the window by `jobs.created_at`, plus the stuck signals (age, dry rounds, rounds, gate retries, stuck items, waiting by reason) over every live job, read from the job module's own constants. |
| `analytics_pipeline/landing.rs` | The landing queue block over `vcs_requests`: wait and run percentiles, status mix, failure buckets, conflicts and what waits for a person. `failure_reason` is never serialised. |
| `analytics_pipeline/postgate.rs` | Metric 7, the post-merge gate: today's colour, phase, red groups and culprit from `postgate_state`; red seconds, `→ red` events and daemon reverts over the window from `postgate_transitions` and `vcs_requests` (a red with no recorded start counts only from when recording began). |
| `analytics_pipeline/pressure.rs` | The slot pressure block: how often the scope sat at its slot limit and its peak, from slot samples, plus the share of jobs waiting for a slot. |
| `analytics_pipeline/sampler.rs` | The slot sampler: records house and per-project slot samples every minute, rolls them up daily and prunes old rows. A failed tick is logged and skipped. |
| `analytics_pipeline/stats.rs` | PURE arithmetic shared by the pipeline blocks: nearest-rank `percentile`/`dist` (p95 omitted under five values), `ratio` (`None`, never 0 or NaN, on an empty denominator), `parse_at`/`secs_between` (RFC 3339 and SQLite `CURRENT_TIMESTAMP` spellings) and `day_of`. |
| `app.rs` | Root of the `nucleos-app` crate (sources stay in `core/src`): the top modules nothing in `nucleos-core` reads. It depends on `nucleos-core`; the daemon binary depends on both. |
| `archive.rs` | TODO: say what this file is responsible for. |
| `archive/read.rs` | TODO: say what this file is responsible for. |
| `archive/tests.rs` | TODO: say what this file is responsible for. |
| `area.rs` | Areas: the registry of fields of work an agent can belong to, and the principles learnt per area (scope `area:<slug>` in `knowledge`). The registry API; the study, exam and prompt-block parts live in `area/`. |
| `area/admission.rs` | The mechanical filter a candidate area principle passes before the judge sees it: length, generality, actionability, tombstones, duplicates and contradictions. No agent runs here. |
| `area/admission/tests.rs` | The admission filter's tests. |
| `area/agent_run.rs` | The seam between the area pipeline and the agents it asks for text: everything that runs an agent goes through `AgentText`, so the pipeline is testable without an `AppState`. |
| `area/block.rs` | The area principles block of a specialist's prompt: the area's permanent principles ordered by exam gain, a few trial ones, and a titles-only index of the rest. |
| `area/classify.rs` | Puts user-made agents into an area by a keyword match on their speciality. No LLM, no network: what the table does not recognise stays unset. |
| `area/exam.rs` | The exam task bank: key validation and the exam constants. Parent of `exam/`. |
| `area/exam/aa.rs` | The A/A check: pairs without any principle run into their own table, the verdict per engine and model, and the log of verdict changes. |
| `area/exam/calibration.rs` | Calibration of the probe tasks: base runs without the principle, admission by mean score, the set closed as ready or without discriminating tasks, and retirement of tasks whose baseline drifted. |
| `area/exam/coding.rs` | Hidden coding tests of the area exam, run in a throw-away directory through the sandbox door. An infrastructure failure is `Scored::Infra`, never a score. |
| `area/exam/design.rs` | The exam's design draws: the task reuse cap, the seeded fair pair order and the seeded uniform task draw. |
| `area/exam/filter.rs` | The cheap decision filter: each task's question asked without and with the principle, replies classified without a judge, and the set moved to calibration or filtered out. |
| `area/exam/gate.rs` | The exam's infra-failure log and the owner decisions it raises, one open decision per question. |
| `area/exam/real_use.rs` | Real use of an area's trial rows: the expiry the consolidate sweep applies to them (never examined, never proved in time) and the demotion when the target failure recurs. |
| `area/exam/restore.rs` | Causal restoration of exam tasks retired on invalid results alone: runs the data-only migration 0361 text, records the original retirement before clearing it, never deletes. |
| `area/exam/round.rs` | One exam round: the same sample of tasks answered by the area's subject agent with and without the principle on trial, scored mechanically and written one result row at a time. |
| `area/exam/scoring.rs` | Judge-free scoring: K deterministic checks per task (score = passed / total), the final-answer and echo-stripping rules, the context hash, and the legacy scorer of tasks without checks. |
| `area/exam/sprt.rs` | Wald's sequential probability ratio test over the exam's pair outcomes: constants, boundaries and the pure decision. |
| `area/exam/stats.rs` | Exact binomial and Fisher tests, and the A/A verdict and infrastructure-asymmetry predicates built on them. |
| `area/exam/taskgen.rs` | Probe tasks written per principle: the generator prompt, candidate validation and the task set stored under the principle text's hash; changed text invalidates it. |
| `area/exam/tests.rs` | Parent of the exam's tests: the fixtures more than one of them needs (scripted runner and executor, seeded agents, trial rows). |
| `area/exam/tests/aa.rs` | The A/A check: its rows, run order, task reuse, infra discard, verdict per engine and the verdict log. |
| `area/exam/tests/calibration.rs` | Calibration: the admission and retirement bands, base runs and resumption, the set's final status and drift retirement. |
| `area/exam/tests/design.rs` | The reuse cap, the seeded pair order and the seeded task draw. |
| `area/exam/tests/e2e.rs` | Protocol v3 end to end through `run_due`: promote, expire, filter rejection, blocked gate, v2 history and ties. |
| `area/exam/tests/expiry.rs` | Expiry of area rows by area runs, idleness and age, and the exemptions. |
| `area/exam/tests/filter.rs` | The decision filter: letter classification, the net count, the set's status, pinning and resumption. |
| `area/exam/tests/gate.rs` | The infra-failure row and the idempotent owner decision. |
| `area/exam/tests/history.rs` | Exam result history: the validity migrations and the audit constraint on result rows, plus an ignored check of those migrations on a copy of a production snapshot. |
| `area/exam/tests/kit.rs` | Fixtures of the v3 exam: a scripted runner with checkable replies, and seeders for probe tasks, candidates, v3 pairs and A/A pairs. |
| `area/exam/tests/launch.rs` | The real `RunExamRunner` against a fake CLI: what the two conditions hand the runner (the principle reaches the prompt, and only it differs). |
| `area/exam/tests/launch_config.rs` | The two conditions of a pair run on one recorded engine/model/effort/tool configuration, with no machine knowledge, and the result rows carry that audit. |
| `area/exam/tests/notices.rs` | Where the owner's exam notices go: the Other topic, and nowhere for one that changes no decision. |
| `area/exam/tests/pairs.rs` | The pair loop over probe tasks: graded rows, reuse cap, exhaustion, infra failures and the SPRT verdict. |
| `area/exam/tests/protocol_v3.rs` | Exam protocol v3 schema (migrations 0381, 0382): the pair identity a valid result row must carry, the probe-task tables, and v2 rows staying readable without counting. |
| `area/exam/tests/recurrence.rs` | Demotion of an area row by real use: the target failure recurring in runs that showed it. |
| `area/exam/tests/rounds.rs` | One exam round: subject choice, which tasks, what each condition carries. |
| `area/exam/tests/scoring.rs` | The graded scorer: each check kind, the final answer line, prompt-echo stripping and coding checks from the sandbox totals. |
| `area/exam/tests/sprt.rs` | The pure SPRT decision: boundaries, fastest promotion and expiry, ties and the pair cap. |
| `area/exam/tests/sprt_sim.rs` | Seeded Monte Carlo check of the SPRT rule's alpha and power with ties, the pair cap and task reuse. |
| `area/exam/tests/stats.rs` | Known values and edges of the exact tests, and the thresholds of the A/A and infrastructure predicates. |
| `area/exam/tests/suspension.rs` | The exam-promotion switch: suspended keeps status, results and trial slots (no promotion, no expiry by age), active promotes, and the revalidation backfill. |
| `area/exam/tests/switches.rs` | The owner's `area` switches over the exam: with the effective exam setting off (either switch off) `run_due` makes no model call and writes nothing. |
| `area/exam/tests/taskgen.rs` | The per-principle task generator: candidate validation, one generator run per principle text and superseded sets. |
| `area/exam/tests/tasks.rs` | The task bank: key validation, scoring and the coding harness. |
| `area/exam/tests/validity.rs` | Exam result validity: old rows kept but ignored by every reader, causal task restoration, the migration flow, and the suspended automatic effects. |
| `area/exam/tests/verdict_v3.rs` | The pair verdict: graded outcomes, the SPRT decision, the per-kind tally, the tie-rate notice and the persisted verdict record. |
| `area/exam/tests/verdicts.rs` | The verdict over rounds, `run_due`, and the retirement of tasks that do not discriminate. |
| `area/exam/verdict.rs` | The verdict of the exam: gain per finished round, the promote / expire / continue decision, the retirement of tasks that stopped discriminating, and the v3 pair verdict with its tally, tie-rate notice and persisted record. |
| `area/settings.rs` | The `area` settings document `AreaConfig { study, exam }`, both off by default: study gates the study loop and trial lines in prompts, the effective exam is `study && exam`; `finish` refuses exam on with study off. |
| `area/study.rs` | The study queue: which areas wait for a research pass, and the in-flight guard that keeps one area from being studied twice at once. Each is one SQLite transaction. |
| `area/study/ingest.rs` | Writes a parsed study into the library: judged principles as area trial rows in one transaction, exam tasks before it, rejections after it. |
| `area/study/parse.rs` | **Pure.** Reads the researcher's reply into principles and exam tasks. |
| `area/study/prompt.rs` | The researcher's task text and the output format it must follow. |
| `area/study/tests.rs` | The study queue, parsing and ingest tests. |
| `area/study_trigger.rs` | Decides when an area is due for a study. Runs on the distillation tick, so every check is a cheap read and the whole is idempotent. |
| `area/study_trigger/tests.rs` | The study trigger's tests. |
| `area/tests.rs` | The area registry, prompt block and read-model tests. |
| `area/views.rs` | Read models of the area routes: one summary per area and the full detail of one. The SQL lives here, not in the HTTP handlers. |
| `assistant.rs` | Parent of `assistant/`. Orchestrator turns for channels and app chats: one turn per chat, session resume, the spawned run, and model choice, where a `chats` row outranks the origin rule. |
| `assistant/chat_key.rs` | Which key a rooted turn's CLI carries and when it is minted. Mint a key only when a CLI process is spawned: a kept process keeps the key it was spawned with. |
| `assistant/chat_move.rs` | Assistant half of moving a chat to another machine: `begin` (freeze, then wait for or cut the turn) and `abort_and_resume`. The pure state and database rules are `chats/transfer.rs` in `nucleos-core`. |
| `assistant/compaction.rs` | `/compact` on the assistant side: starts the compaction turn, settles it, forgets the old session and carries the handoff into later turns' history. |
| `assistant/history.rs` | Replaying a conversation into a turn with no session to resume: the verbatim tail, the older exchanges rolled up into a summary, and the editor handover. |
| `assistant/linked.rs` | Delivers a linked browser agent's reply to its mother chat at the end of the agent's turn, through the relay brakes, and records each attempt. |
| `assistant/live.rs` | The live-process pool, barriers, idle policy, and reaping. |
| `assistant/rotation.rs` | Root-chat rotation: past a soft context threshold, a shell chat with no waiting child starts its next turn fresh from a stored, redacted rehydration prefix. |
| `assistant/send.rs` | Message origins, sending, queued delivery, and images. |
| `assistant/serve.rs` | Serving turns and tracking background task output. |
| `assistant/slash.rs` | Parent of `assistant/slash/`. Slash commands typed in a chat, run by the daemon so every engine sees the same thing; owns their outcome and error types. Knows nothing about chats or models. |
| `assistant/slash/capabilities.rs` | One table of what each chat engine can do per capability, refusing only where the table says no. Kept apart from `agents::capabilities`. |
| `assistant/slash/compact_prompt.rs` | The `/compact` prompt: `COMPACT_PROMPT_VERSION` (`nucleos-compact v1`, stored on each `chat_compactions` row), the versioned text and `build(focus, date)`, which fills the header date and appends a non-blank focus last. Pure; a changed text needs a new version. |
| `assistant/slash/expand.rs` | Turns a command or skill file into the prompt every engine receives, substituting arguments and reporting what only the CLI could honour. Pure: the caller reads the file. |
| `assistant/slash/help.rs` | The `/help` and `/commands` cards: every command grouped by source with shadowed ones marked, or one entry in full for `/help name`. An unknown name is `SlashError::Unknown` with suggestions. |
| `assistant/slash/model_pick.rs` | `/model <argument>` resolved against the model menu: `default` unpins, then an exact id, then a label or unique prefix, without regard to case. Zero or several matches are an error text listing up to eight choices. Pure over the choices the caller read. |
| `assistant/slash/parse.rs` | `/name arguments` taken apart: `[A-Za-z0-9][A-Za-z0-9_.:-]*` names, `rest` raw and `argv` split with quotes and a backslash before a quote. Pure, and decides by shape alone: `//text` and `/etc/hosts` are not commands, an unclosed quote is `InvalidArgument`. |
| `assistant/slash/registry.rs` | The slash command registry: built-ins joined with project, personal and plugin commands, where a name taken by an earlier source shadows later ones. |
| `assistant/slots.rs` | Per-chat turn slots, steering, stopping, and immediate answers. |
| `assistant/spontaneous.rs` | Between-turn watching and spontaneous assistant turns. |
| `assistant/turn.rs` | Local turns, runner selection, deadlines, and assistant turn launching. Parent of `assistant/turn/`. |
| `assistant/turn/outcome.rs` | What a turn's CLI output settles into: `failure_text`, `settled_reply`, and `follow_task_events`, which applies `task_*` lines to the chat's task rows while the turn streams. Used by `turn` only. |
| `assistant/turn/prewarm.rs` | Warms an open chat's CLI process before its first message and decides when to do so. Re-exported from `turn`. |
| `assistant/turns_impl.rs` | The real `assistant_types::Turns`, installed into `AppState::turns` by `main.rs` (`assistant::install_turns`): how voice and the browser panel, which sit below the assistant, start a turn. |
| `assistant_types.rs` | What the library needs from the assistant, which lives in `nucleos-app`: shared types, refusal strings, MCP config builders and the `Turns` hook. `assistant` re-exports it all. |
| `assistants.rs` | The assistant factory: builds the local or hosted assistant for a chat's route and optional pinned model, and answers the model picker's questions. Cloud (agent CLI) turns are not served here. |
| `attention.rs` | The owner-presence brake: client heartbeats and in-flight runs decide whether a new run may start. Missing heartbeats allow, broken reads fail closed. Never starts or schedules a run. |
| `auth.rs` | Local token generation + the bearer-token middleware on protected routes. |
| `auth/chat_door.rs` | The chat-turn doors `require_token` opens from the database: a chat run's `/browser/*` access and starting a linked browser agent. Fixed scope tables stay in `auth.rs`. |
| `auth/grave.rs` | The routes a paired remote device may call only inside a live step-up window. Who reaches which route stays in `auth.rs`; how step-up is granted stays in `remote.rs`. |
| `auth/remote.rs` | Remote-device admission mechanics: gateway/self/refused route exceptions, the segment-policy gate, and the paired-device request extension. The segment policy itself remains in `auth.rs`; this module never authenticates or stores a session. |
| `auth/scoped_routes.rs` | `COUNCIL_ROUTES` and `TEAM_ROUTES`: the route tables of a council seat's key and a team run's key, with the reasoning for each entry. Read by `permits` in `auth.rs`. |
| `auth/tree_door.rs` | The tree-run door `require_token` opens from the database: `tree_run_admits` (a tree node's run key on its own tree's `branch_start`, status and cost reads, and its own node's open/update/close) and `tree_route_id`, the path-id reader the vcs door shares. |
| `auth/vcs_door.rs` | The tree-run vcs door `require_token` opens from the database: `vcs_tree_run_admits` (a tree node's run key queuing a merge of its own worktree branch on `POST /vcs/requests`, and reading its own tickets on `GET /vcs/requests/{id}`). The fixed scope tables stay in `auth.rs`. |
| `automations.rs` | Parent of `automations/`. Owner-written project rules of the shape event, conditions, action, run through the daemon's own machinery and never through an agent. |
| `automations/ci_incident.rs` | `Action::OpenIncident`: a red CI of a pushed sha opens or grows the branch's `ci-red:<branch>` incident, and a later green closes it. Log text is untrusted and goes only into the bounded excerpt. |
| `automations/ci_watch.rs` | The CI watch: state of the CI of every sha an automation pushed (the `ci_watch` table), and the pure `decide` of what one poll of `gh` concludes. |
| `automations/dispatch.rs` | The engine: an event comes in, the project's enabled rules that answer it fire once each. Touches no git; writes `automation_firings` and, for a `push`, queues a daemon-only `push-sha`. |
| `automations/firings.rs` | The log of rule firings, unique per `(project_id, rule, event_key)` so a re-emitted green records one firing and queues one push. |
| `automations/preconditions.rs` | Answers why an automation trigger cannot fire under a project's `autopilot` rules; read by the settings guard, the health readout and warning logs. |
| `automations/testkit.rs` | Shared fixtures of the automation tests: a scripted `CiGh` and a project whose `origin` is a GitHub repository. No network, no `gh` binary. |
| `backfill.rs` | Background data-backfill runner: `register(name, batch_fn)`, bounded idempotent batches with a yield and retry on busy after `storage::open`, and a done marker per backfill in `backfills` (migration 0375). Migrations carry DDL only. |
| `background.rs` | Binary-only periodic maintenance loops started by `main`: cached-web retention and conductor liveness observations. It decides neither startup configuration nor work admission. |
| `backoff_store.rs` | Durable backoff state (`backoff_state`) keyed by kind and key, and the SQL for it. The delay arithmetic stays with each caller. |
| `brain_folders.rs` | The brain's folder tree for notes and lessons: shared types, name validation, errors and the event writer. A folder is a place only and never affects scope or status. |
| `brain_folders/backfill.rs` | `default_for` (project → `Projects/<scope_id>`, machine → `General`, else Inbox), `default_for_note`, and the `brain_folders_fill` backfill that files pre-0400 rows with no events. |
| `brain_folders/events.rs` | `list_events`: one folder's `brain_folder_events` (who, event, time, item and folder paths; never note text), newest first, capped at 500. |
| `brain_folders/items.rs` | The lesson (`knowledge.folder_id`) queries, `move_item`/`move_item_in` (folder_id only), `item_slug`, `item_path` and `resolve_item_path` (by the `~k<id>`/`~n<id>` suffix alone). |
| `brain_folders/notes.rs` | The only `owner_notes` SQL outside `owner_notes.rs` (its guard allows this file): folder, title, counts, listing and fill of notes, plus the agent reads `brain_tree` uses (`agent_note`, `search_notes`: active notes only). |
| `brain_folders/ops.rs` | Folder operations with their checks and events: create, rename, move (cycle, depth 8, sibling clash), delete (empty only), bulk `move_contents` in one transaction, owner-only visibility and folder text. |
| `brain_folders/rule_tests.rs` | Tests of the folder rules: schema, never NULL or orphan after each operation, atomic bulk move, a move changes only `folder_id`, old paths after renames, who is logged, owner-only visibility, the registered backfill. |
| `brain_folders/suggestion_tests.rs` | Tests of the folder suggestions: majority and threshold, ties, several themes, excluded items, dismissal, stale rows, accept as the owner, and that a theme alone moves nothing. |
| `brain_folders/suggestions.rs` | Folder suggestions for Inbox items from accepted themes: recompute, list, accept (the owner's move) and dismiss; ids and a score, never note text. |
| `brain_folders/tests.rs` | Tests of the folder tree: migration and fill, typed errors, moves, paths, visibility, events and the no-orphans helper. |
| `brain_folders/tree.rs` | Reading the tree: folder paths and their resolution, depth and subtree walks, `effective_agent_visible`, `list_tree` with counts, items and the unfiled count, `orphan_count`. |
| `brain_folders/writer_tests.rs` | Tests that every non-test writer of `knowledge` and `owner_notes` sets `folder_id` (source sweep, writers leave no NULL or orphan) and that a move changes no reader result (`for_scope`, `recall`). |
| `brain_tree.rs` | What an agent may read of the brain tree (`ls`, `read`, `search`), behind `/brain/tree/*` and the `brain_*` MCP tools: notes only from `agent_visible` folders, lessons only `active`, titles, bodies, digests and folder texts scrubbed, 100 to a page, at most 20 hits. No `owner_notes` SQL of its own. |
| `brain_tree/tests.rs` | Tests of that boundary: hidden folders forbidden on ls/read/search, inherited visibility cut at a subfolder, proposed lessons invisible, subtree limit, scrub, paging and path errors. |
| `brain_tree/write.rs` | What an agent writes of the brain tree (`brain_write`, `brain_move`): only `proposed` lessons with `source='agent'` through the WIP-braked `knowledge::propose_in_with`, and moves of a live lesson's `folder_id`. |
| `brain_tree/write_tests.rs` | Tests of those writes: proposed-only and invisible to `for_scope`/`recall`, `too_large`, Inbox fallback, event `who`, scrub, forbidden moves, and the reader test that a move leaves prompts unchanged. |
| `brief.rs` | The pool-facing half of the knowledge store: FTS ranking, `brief::of` (select the chain for a run, never writes), `brief::record` (one trace row per candidate) and `trace_of`, the read behind `GET /runs/{id}/knowledge`. |
| `browser.rs` | Parent of `browser/`: the browser pillar's domain over `browser_profiles`, `browser_sites` and `browser_sessions`, plus the `/browser/*` handlers; the only module that touches those tables, and `grant` is the only writer of `browser_sites`. |
| `browser/embedded.rs` | The daemon side of the shell's embedded browser (`/browser/embedded/*`): the in-memory registry of per-project registrations, the queue of `open`/`close`/`focus` requests the shell consumes, and the per-session human owner flag. |
| `browser/embedded_close.rs` | Frees what an embedded session holds in the sidecar when the session ends: a best-effort sidecar `close`, and `tab_closed`, which backs `POST /browser/embedded/sessions/{id}/closed`. |
| `browser/embedded_owner.rs` | `POST /browser/embedded/sessions/{id}/owner`: the shell hands an embedded session to the human or back to the agent, setting the owner flag and detaching or reattaching the sidecar, control token only. |
| `browser/handlers.rs` | HTTP handlers, request bodies, and error mappers for the browser pillar. |
| `browser/live.rs` | Proxies a browser session's live frame stream to the shell while it shows pixels, cutting it when that stops. Refused to run requesters; frames are never decoded, logged or stored. |
| `browser/local_origins.rs` | The per-project `local_origins` setting (loopback origins agent browsers may open), its validation and the owner decision filed on a loopback refusal. |
| `browser/owner_tabs.rs` | In-memory state for agents working in the owner's tabs: bindings, one lease per tab, idle expiry and pause. Mark a tab human before telling the sidecar to detach. |
| `browser/owner_tabs_routes.rs` | HTTP routes for owner tabs: bind/unbind, listing and pause/resume for the shell UI, and the agent verbs routed to the leased owner tab by sidecar attach on `target_id`. Route and JSON names are documented in its top doc comment. |
| `browser/owner_verdicts.rs` | What the owner's answer to a held cross-site navigation does to a verb's answer: `site_denied` / `site_pending` refusals of an act, `stopped` entries for earlier navigations, the `navigation` note. Pure; asking and answering the sidecar stays in `owner_tabs_routes.rs`. |
| `browser/panel.rs` | Who owns a browsing session and whether that owner is still there, and delivery of text typed in the browser panel to the owning chat or run. |
| `browser/route_embedded.rs` | Routes `browser_open` and `browser_close` to the shell's embedded browser, falling back to headless on any failure. A session never migrates between the two paths. |
| `browser/seat.rs` | The person's seat in the agent's headless browser: take, input and answer, plus the in-memory `SeatState` (the `seat_nonce` per session and the "wheel returned" announce-once flag). The nonce lives in memory only and is never logged. |
| `browser/wheel.rs` | The wheel state machine: the agent asks, a person accepts, drives and hands it back. Holds no SQL (`browser.rs` owns it); `keep` is the only caller of `browser::grant`. |
| `capabilities.rs` | What a role needs from a model, what a model declares, and what each local-model role does about a gap, including discovery and its cache. Starts no runs or turns. |
| `capture.rs` | Capture requests: one per job that went wrong, opened and expired by the distiller's worker, answered or dismissed by the owner; renders the fixed question (no model) and redacts it before the write. Knows an answer only as a note id; never logs a question or an answer. |
| `capture/digest.rs` | The daily digest of capture questions: `render` builds the digest text, `candidates` picks the open questions it covers, and `run_if_due` posts it once the configured hour has passed. |
| `central.rs` | Central and nodes: the protocol version, the `schema_meta` keys the feature owns (`central.role`, `central.rules`, `central.rules_copy`, `central.verdict`, `central.link`) and the two helpers that read and write them. Parent of `central/`. |
| `central/clone.rs` | First-time clone of a project on this machine: picks the target folder, clones, onboards and adds a `shadow` roster row, removing the folder on failure. |
| `central/context.rs` | The shared context of a project across machines; module root of `central/context/`. |
| `central/context/api.rs` | `POST /context/entries`, the route behind `memory_append`, `decision_append` and `context_list`: validates single-line fields, resolves the caller's project from its worktree, appends through `entries::append`, then `view::ensure`. |
| `central/context/drift.rs` | Imports the hand edits of the generated files when their hash differs from the last written one; a first run is the legacy import. `HandEdits::ReadOnly` (a machine that does not hold the project) quarantines the edited lines as `read_only` instead of importing them. |
| `central/context/entries.rs` | Memory and decisions as an append-only log: validated append, idempotent remote insert and live or superseded reads. Secrets are refused or quarantined. |
| `central/context/file_sync.rs` | Replication of context file versions: fork classification, append on the central, ingest with path, size and secret checks, and writing replicated heads to disk. |
| `central/context/files.rs` | Versions the state-dir files (plans, specs, loops, notes, spikes, handoffs) as append-only rows: scanning disk for changes and storing pulled versions. |
| `central/context/legacy.rs` | Parses `- YYYY-MM-DD [topic] fact` lines and decision blocks into entries (`parse_lines`, `split_header`) and imports them with deterministic ids, stable `created_at` and secret quarantine (`import_text`). |
| `central/context/log.rs` | The central's `context_log` (migration 0334): `log_insert`, the one writer of the append-only log a node pulls from (entries now, file versions later); `item_id` is unique, so a replay is a no-op. |
| `central/context/paths.rs` | Path safety for replicated files (I9): `safe_rel_path` (normalizes `\`, refuses traversal, absolute, drive, UNC, `:`, reserved device names, trailing dot or space, a first segment outside `SYNCED_DIRS`) and `safe_join` (also refuses symlink or junction components). |
| `central/context/pull.rs` | The node's pull of a project's context from the central with a cursor, plus the central's paging side. Nothing pulled is queued back in the outbox. |
| `central/context/pull/tests.rs` | Test-only: the context pull (paging, own-origin skip, cursor, no-echo, pending duplicates of the head). |
| `central/context/view.rs` | Generates `memory.md`, `decisions.md` and `memory-archive.md` from the live and superseded entries: `render`, and `ensure` (imports drift, renders, writes only what differs through a temp file and a rename, stores the written hash in `schema_meta` `context.view_hash.<project>.<file>`). |
| `central/gate.rs` | The protocol gate: `refusal` (node, linked, stored verdict `Outdated`), `gated` routes, the `refuse_outdated` middleware (409 `protocol_outdated`), and `refusal_on` for `concurrency` (`NoRoom::ProtocolOutdated`). Reads the stored verdict only; no network. |
| `central/handoff.rs` | Changing the central machine: exports the project and rules bundle, imports it on the new central and demotes the old one. No automatic election. |
| `central/holder.rs` | The active holder of a project, stored with an epoch: read, and compare-and-swap move (central only). |
| `central/ingest.rs` | The central's receiving side: applies node batches idempotently into replicated rows and context entries, and reports totals over the unified runs view. |
| `central/link.rs` | The node side of the link: `join` (pairing code to session, hello, rules copy, `node` role), the `NodeCredentials` trait over the OS credential store, and the origin rule. |
| `central/metrics.rs` | The metric screens across machines: `machines` (this daemon first, then each bound node, by device name) and the replicated per-day devtime rows (`replica_day_rows`, `replica_session_counts`) the devtime overview merges; the unified views are migration 0326. |
| `central/origin.rs` | A project folder's git `origin` for the roster and the registry (`roster_origin`, cached per folder; `strip_credentials`); `http/projects.rs` calls it. |
| `central/outbox.rs` | The node's outbox of replicated row changes, filled by trigger or from Rust in the writer's transaction: batch, acknowledge, fail and enqueue history. |
| `central/payload.rs` | The slim projection a node pushes per outbox row: an allow-list per kind, never a prompt, stream or local path. |
| `central/readonly.rs` | Makes a machine that does not hold a project read-only for it: refuses runs and context appends, with no owner override and no network. Chats and reads stay open. |
| `central/registry.rs` | The project registry: mints a uid per slug and remote, and handles the node's copy and project descriptor, which never carries a path. |
| `central/role.rs` | This daemon's role (`central`, `node`, `unset`) in `schema_meta`. |
| `central/rules.rs` | The rules the central publishes to its nodes (protocol window, workflow bundle, the central's machine id), the window check, and the node's stored copy of them. Only meaningful on the central. |
| `central/sender.rs` | The node's sender loop: pulls context, pushes the outbox in batches with backoff and retry pacing, and refreshes the rules copy. |
| `central/span_days.rs` | The span-time-per-UTC-day SQL (`SPAN_DAY_SQL` and its project and session forms), `SpanDayRow`, `session_span_day_rows` and `bucket_of` (the price-bucket of a prompt size); `devtime/store/reads.rs` re-exports them, so the local read and the node payload share one query. |
| `central/take.rs` | Taking a project over on this machine: pre-flight checks, clone, pull, then move the holder. Keep the holder move after the clone and pull, so a failure leaves it unmoved. |
| `central/take/tests.rs` | Test-only: take against an in-process central with a call log (order, refusals leave the holder unmoved, stale epoch, retry reuses the clone, the central's direct path). |
| `channels/access.rs` | Access policy, pairing, primary channel and management routes. |
| `channels/access/identities.rs` | Identities: list, forget and home conversation. |
| `channels/access/pairing.rs` | Pairing codes: mint, status, cancel and redeem. |
| `channels/bus.rs` | `ChannelsBus` and `Cadence`: the channel hub's change and tick sources. |
| `channels/commands.rs` | Chat commands: the `Intent` type and the router from a chat message to one, including `/note`. Redact note text before storing it; it never reaches a log. |
| `channels/conformance.rs` | Test-only: contract conformance scenarios. |
| `channels/contract.rs` | Channel contract types: the shapes adapters and the núcleo exchange. |
| `channels/contract/conformance.rs` | Test-only: runs every fixture of the shared contract tree (`sidecars/lib/channelkit/contract/fixtures/index.json`) through the strict decoders: index vs tree, coverage, and valid/invalid conformance. |
| `channels/contract/decode.rs` | Strict two-stage decoding of the adapter contract: the engine (`decode`, `Shape`, `ErrorCode`, `ContractError`, duplicate-key pass), the hand-written T7 grammars, and the hello, error, media, ack and renew shapes. |
| `channels/contract/decode/event.rs` | The `event` and `event_response` shapes and the valid event -> `InboundEvent` conversion. |
| `channels/contract/decode/outbox.rs` | The `outbox_response` and `action` shapes: the wire types and validation of what the núcleo sends an adapter. |
| `channels/fake.rs` | Test-only: a fake adapter used by the contract scenarios. |
| `channels/inbound_limit.rs` | Rate limit of unknown senders (per sender and per channel, fixed one-hour windows, bounded memory), asked by ingest before a `channel_events` row is written; excess is counted and dropped. |
| `channels/ingest.rs` | Adapter ingest: `hello` and `events`. |
| `channels/media.rs` | Media bytes, transcription and turn input. |
| `channels/mod.rs` | Parent of `channels/`. The channel hub: message channels as adapters over one contract; `ChannelsRuntime` and the route table. Inert in phase 1 (no configs, no channel launched). |
| `channels/outbox.rs` | The outbound queue with leases; the adapter-facing routes. |
| `channels/outbox/ack.rs` | Outbox acknowledgement handling. |
| `channels/outbox/degrade.rs` | Outbox degradation of unsupported content. |
| `channels/outbox/lease.rs` | Outbox lease handling: claim, renew, expiry. |
| `channels/owner_notice.rs` | Tells the owner through the primary channel that a question is parked (after 60 s) or a long turn ended; the text carries the tool's name and a link, never tool input. |
| `channels/port_tests_commands.rs` | Test-only: v1 Telegram tests ported to the chat commands, access policy and strings (`port_<original_name>`). |
| `channels/port_tests_flow.rs` | Test-only: v1 Telegram tests ported to ingest, replies, routing and media (`port_<original_name>`). |
| `channels/registry.rs` | Channel manifests, per-channel configuration, in-memory presence, hello handling and the `GET /channels` readout. |
| `channels/replies.rs` | Turn cycle and queue notices sent back to a channel. |
| `channels/routing.rs` | Notifications to the primary channel. |
| `channels/routing/alerts.rs` | Kill switch and budget pause/resume announcements to the primary channel, and the gate that spaces spend-driven budget evaluations. |
| `channels/routing/announce.rs` | Feed lines to the primary channel's outbox (policy, category topic, project prefix, repeats, 24 h TTL). |
| `channels/routing/category.rs` | Which topic category a feed kind belongs to (`category_of`, pure). |
| `channels/routing/dedup.rs` | The in-memory record of feed messages just sent, so a repeat within 10 minutes is dropped. |
| `channels/routing/digest.rs` | The hourly digest of refused actions to the home conversation, and its marker. |
| `channels/routing/policy.rs` | Per-channel notification policy: resolving, merging and storing it. |
| `channels/routing/render.rs` | One readable line per feed kind: emoji, project, names, the length cut (pure). |
| `channels/routing/seed.rs` | Routing cursors per channel (seed, reseed, turn watermark) and the routing state readout. |
| `channels/schema.rs` | Test-only: checks that migrations 0220-0227, 0230 and 0237 create the channel tables, indexes and CHECKs. |
| `channels/streaming.rs` | Progress streaming of a running channel turn: throttled edits of the ack message with the live text tail, and the "finished" edit at turn end. |
| `channels/strings.rs` | Single table of user-visible channel text. |
| `channels/switch_tests.rs` | Test-only: tests for the Telegram channel switch (`telegram_switch.rs`). |
| `channels/telegram_switch.rs` | The Telegram channel switch. |
| `channels/testkit.rs` | Test-only: helpers that build a real `AppState` over a fresh pool. |
| `channels/tokens.rs` | Button action tokens and their housekeeping. |
| `channels/topics.rs` | `channel_topics` read side: the per-pass `TopicMap` and its fallback destination. |
| `channels/topics/http.rs` | Shell routes: topic status per category and forced recreation. |
| `channels/topics/lifecycle.rs` | Eager topic creation, `create_topic` ack, deleted-topic re-route and the owner notice. |
| `channels/topics/lifecycle_tests.rs` | Topic creation, refusal, timeout and deletion behaviour. |
| `channels/topics/rename.rs` | Startup rename in place of topics whose stored name is not the canonical one: `rename_topic` enqueue, ok ack, failure warned once per cause. |
| `channels/topics/rename_tests.rs` | Rename idempotence, kept thread, failure keeps the name and warns once. |
| `channels/video.rs` | Inbound video for a turn: stamped frames and transcript via ffmpeg/ffprobe; `video.yaml`. |
| `chats.rs` | The conversations opened in the app, which is the window's list. Owns `Brain`; `brain_of` returning `None` means nobody chose. `waiting` is computed at read time, never stored as a flag. |
| `chats/auto_resume.rs` | A chat turn a restart interrupted resumes itself: the `chats.auto_resumes` count (migration 0281), `AUTO_RESUME_LIMIT`, and the queued resume `reconcile_orphaned_runs` asks for. SQL on `chats`/`chat_queue` only. |
| `chats/codex_mcp_install.rs` | Writes the `[mcp_servers.nucleos]` table into `~/.codex/config.toml` (comment-preserving `toml_edit`, `.bak` once, atomic rename); env as names only. No SQL. |
| `chats/compactions.rs` | The SQL of `/compact` handoffs (`chat_compactions`): insert pending, settle idempotently from the turn end or the route, read the active one and clear. |
| `chats/groups.rs` | User-defined groups for the Chats column (migration 0157): CRUD and assignment; deleting a group ungroups its chats. Never touches turns. |
| `chats/links.rs` | Which conversation a browser agent answers to (`chat_links`): one active link per child, history kept, cycles refused. Chat ids carry no foreign keys. |
| `chats/list.rs` | What a chat list row says beyond its columns: the running turn's tool (read incrementally from the run's tail), the pending-question preview and the archived count. Never reads a tail for a chat that is not working. |
| `chats/mcp_import.rs` | Imports stdio MCP servers from Claude and Codex config files into the registry, never overwriting or enabling one. Errors never quote file contents, which hold secrets. |
| `chats/mcp_servers.rs` | The NucleOS MCP server registry and per-chat toggles. `env` values are secrets and are never serialised. Servers reach a turn only under unrestricted tool policy. |
| `chats/notices.rs` | Department messages shown in a conversation without it answering (`chat_notices`). A notice is not a relay or a `runs` row, and it never reaches the model. |
| `chats/seed.rs` | Copies the workflow skills and agents into a chat's git worktree when it has none, and wires the classifier hook. Never copies `settings.json` or anything else. |
| `chats/tasks.rs` | The `chat_tasks` rows for work a chat turn launched that can outlive it. Owns that SQL only, not task authority or process reaping; never estimates a price. |
| `chats/transfer.rs` | The state of a chat move on this machine: moved and frozen markers, the gate asked before a turn starts, and `begin`. |
| `chats/transfer_code.rs` | The code half of moving a chat: probe, capture and materialize the repository changes. Only tracked changes and untracked, non-ignored files travel. |
| `chats/transfer_history.rs` | The chat's run history inside the transfer package: collects the shipped columns, newest first within caps, and inserts them on the destination marked as imported. |
| `chats/transfer_package.rs` | The package a chat travels in and its build and idempotent import. `Package` is an allow-list: no secrets, settings or device state. |
| `cli.rs` | Binary-only: the command-line subcommands that run instead of the daemon, and their argument helpers. |
| `conductor/context.rs` | Stub, not implemented yet: context-fill limits and verdicts. |
| `conductor/continuation.rs` | Stub, not implemented yet: continuation of a handed-off node. |
| `conductor/depth.rs` | Stub, not implemented yet: child-node depth guards. |
| `conductor/http.rs` | Stub, not implemented yet: the conductor's HTTP routes. |
| `conductor/liveness.rs` | Stub, not implemented yet: session liveness classification. |
| `conductor/mod.rs` | Conductor: session liveness, context limits, depth guards and resume. Module root; declares the submodules. |
| `conductor/resume.rs` | Stub, not implemented yet: run resume after a stop. |
| `conductor/single.rs` | One conductor per project: the in-memory registry behind `POST /conductor/register`; answers the other conductor sessions of the project active in the last 30 minutes so the hook can warn. |
| `conductor/sweep.rs` | Stub, not implemented yet: the liveness sweep. |
| `conductor/unresolved.rs` | Counts the sweep ticks a handoff continuation's launch key stays reserved without a run (`node_watchdog.unresolved_ticks`); at 3 it clears the reservation and writes a feed line. |
| `config.rs` | Parent of `config/`. The typed configuration structs stored as `settings` documents (model pinning, per-project `AutopilotRules`, pillar configs under `config/`) and their validators; callers read values through `settings::get`. The YAML `parse_*` functions remain for the one-off import. |
| `config/central.rs` | `CentralConfig` (`~/.nucleos/central.yaml`, machine document `central`): `clone_parent_dir`, the folder a project taken for the first time is cloned into. |
| `config/commit_prefs.rs` | `CommitPrefs` (personal commit language and attribution preference, outside the repo) resolved from env, then global git config, then the user `commit-prefs` file; `CommitPrefsConfig` (machine document `commit_prefs`) mirrored into that file. |
| `config/council.rs` | Council roster configuration and validation. |
| `config/devtime.rs` | Developer-time configuration and validation. |
| `config/machine.rs` | The daemon's machine-scoped name and Primary/Secondary role. `startup.rs` owns the pure startup decisions that consume this role. |
| `config/models.rs` | Model selection and assistant catalogue configuration. |
| `config/pillars.rs` | Configuration for the email, calendar, verification, web, browser and GitHub pillars. `load_email_config` never errors: a bad file yields the defaults with a warning. |
| `config/run_cost.rs` | What one run cost from its tokens against the model price table: `cost_from_usage` (Codex's input includes the cache, Claude's does not), `price_outcome` for a model name, `stored_cost` (the engine's own figure first, the table only when it reports none). Pure, no SQL. |
| `config/voice.rs` | Voice transcription configuration and hotkeys. |
| `consolidate.rs` | In `nucleos-app`. Periodic pass that writes episodic measurements of each idle project's gate and refused-action history from fixed templates, with no model. |
| `context_fit.rs` | Pure: the context-fit card of a closed work node, turning its signals into under, over or split verdicts with evidence. |
| `context_fit/aggregate.rs` | Read-only per-tree and per-window aggregates of the stored context-fit cards, served by `/analytics/context-fit`. |
| `context_fit/learn.rs` | Suggests context pointers and leaf budget changes from recent context-fit cards; shadow by default, fail-open, and never touches `owned_paths`. |
| `context_fit/store.rs` | The IO half of context fit: gathers a node's inputs on close, stores the card and reads it back for the routes. Fail-open. |
| `context_refs.rs` | Context files an agent or team carries: the `context_refs` table, resolution of a ref against the managed root and (agents only) project roots through `files::resolve_within`, owner CRUD routes, and the daemon-side `read_context` that is exposed as an MCP tool. |
| `council.rs` | Parent of `council/`. The council's roster and the shape of its deliberation in rounds, plus `/council/*`. Does not talk to models, check budget or decide what a seat may call. |
| `council/api.rs` | The `/council/*` HTTP handlers and their views. |
| `council/driver.rs` | The deliberation state machine (`Driver`'s phases: answer, critique, revise, chairman, settle) and its pure step helpers. |
| `council/formats.rs` | **Pure.** Every JSON shape a seat or the chairman returns during a deliberation, and the markdown a synthesis is shown as. Refuses what it cannot vouch for instead of repairing it. |
| `council/launch.rs` | Turning a request into a running council: roster and seat resolution, the MCP config guard, `start`/`start_with`. |
| `council/prompts.rs` | **Pure.** The four prompts a deliberation sends (answer, critique, revision, the chairman's synthesis); what a seat may see in each phase is the whole anonymity guarantee, so it is decided here. |
| `council/rows.rs` | The SQL of `council_runs`/`council_seats`: insert, read, list, synthesis, finish, and the transcript. |
| `council/seat_run.rs` | Running one seat, cloud or local, and recording its step (`Driver::run_seat`). |
| `council/store.rs` | The council's steps: one `council_rounds` row per (seat, round, phase), and position, progress and synthesis on `council_runs` (`0155_council_rounds.sql`). |
| `council/tally.rs` | **Pure.** The arithmetic of a deliberation: Borda scores, ballot agreement, when another round is worth paying for, and the ceiling on calls. |
| `crates/nucleos-base/src/agent.rs` | The catalogue of named agents, its SQL and `/agents` CRUD. Rejects `unrestricted` and deleting an agent a team uses; the id is frozen at creation and never recomputed on rename. |
| `crates/nucleos-base/src/autostart.rs` | Registers OS autostart at login (Windows Scheduled Task, macOS LaunchAgent, Linux systemd unit or XDG entry). Never starts a second daemon; failure is non-fatal. |
| `crates/nucleos-base/src/backup.rs` | Backup files: takes a consistent snapshot, verifies one, and stages a restore for the next startup to apply. |
| `crates/nucleos-base/src/backup/online.rs` | The copy behind a snapshot: SQLite's online backup API in small paced steps on a connection outside the shared pool, into a `.partial` file, falling back to `VACUUM INTO` when concurrent writes keep restarting it. |
| `crates/nucleos-base/src/blob_store.rs` | Large text/bytes as files under `<data>/blobs/<ns>/<id>.<kind>.<codec>`: atomic write returning a ref for a column, read/delete by validated ref (no path traversal), the size threshold, and a batched orphan sweeper that asks the caller which refs are referenced. Knows no table. |
| `crates/nucleos-base/src/browser_client.rs` | Typed HTTP client for the browser sidecar's loopback API: the six verbs, the `Placement` that carries the núcleo's profile decision, and the status-code table that tells a lost session from a fence that is down from a crash. A fence refusal stays a VALUE on a 200, never an error. |
| `crates/nucleos-base/src/browser_policy.rs` | **Pure.** Whether a browsing session may open and in WHICH profile: `decide(..)` -> `Open(Project\|Ephemeral)` or `Refused{recoverable}`. No I/O. Refusals are `reach-undesigned` or `no-one-present`. Exact whole-origin matching; off the list downgrades to a throwaway profile. |
| `crates/nucleos-base/src/command_reader.rs` | PURE: the one reader of a shell line, for `classifier.rs` and `vcs.rs`. Quote- and heredoc-aware for `Shell::Posix`; PowerShell keeps a quote-blind reading. `read` refuses forms that are not a sequence (`$(`, backtick, lone `&`), `segments` never refuses. Says only WHERE boundaries are. |
| `crates/nucleos-base/src/command_reader/parse.rs` | PURE: `command_reader::parse`, a POSIX line read by brush-parser into the flat list of simple commands it runs (nested bodies recursed, with words, redirects and literal variables), fail-closed: every form it does not model is `Parsed::Unreadable`; PowerShell is not parsed. |
| `crates/nucleos-base/src/command_reader/parse/hazards.rs` | PURE: the detectors `command_reader::parse` asks of a value the shell would evaluate as code (arithmetic substitution, variable reference, indirect `${…}`, `@P`/`@E`/`@A`, `test -v`) or of a line two readers could disagree on; over-refuses on purpose. |
| `crates/nucleos-base/src/command_reader/parse/words.rs` | PURE: reading ONE word for `command_reader::parse` — the unquoted text of the pieces brush-parser cut it into, how it was quoted, whether it expands or can assign, and the command substitutions inside it; a piece the walk cannot place is refused with its reason. |
| `crates/nucleos-base/src/command_reader/pwsh.rs` | PowerShell command-name reader: a closed-subset scanner first, a resident `pwsh` parser second. Fail-closed; not yet wired into `classify`/`judge`. |
| `crates/nucleos-base/src/command_reader/pwsh/engine.rs` | Second engine: a resident `pwsh` process that parses with the real PowerShell parser, one base64 request and one reply per line. One request in flight, no automatic retry: a dead child or a timeout leaves the engine `Down`. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner.rs` | Closed-subset PowerShell scanner: the shared state, the nesting and input-size limits, and the entry point. Reads the first word of every simple command; anything unrecognised is an `Err` that falls through to the resident parser. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_expr.rs` | Scanner expressions: operands, operators, member access, indexing and assignments. Only commands nested in groups are collected; a bareword where an operand is expected is an `Err`. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_lex.rs` | Scanner lexing: words, strings, here-strings, comments and backticks. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_stmt.rs` | Scanner statements: statement lists, chains, pipelines, simple commands, redirections and the bracketed groups. Refuses statement keywords it does not model as command names. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_common.rs` | Test-only: the `ok` / `err` helpers the scanner tests share. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s1.rs` | Test-only: scanner skeleton, words, strings and comments, with values fixed against the pwsh 7 parser. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s10.rs` | Test-only: regression tests for the fuzz counterexamples of round 8. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s2.rs` | Test-only: scanner pipelines, chains, separators and redirections. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s3.rs` | Test-only: scanner sub-expressions, parentheses, `@( )`, script blocks and hashtables. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s4.rs` | Test-only: scanner assignments and statement keywords. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s5.rs` | Test-only: scanner fail-closed table, no-panic sweep, size limit and oracle-fixed odd inputs. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s6.rs` | Test-only: real corpus lines with oracle-generated expectations, and the `read_lines` policy. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s7.rs` | Test-only: regression tests for the differential-fuzz divergences. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s8.rs` | Test-only: regression tests for the fuzz counterexamples of round 5. |
| `crates/nucleos-base/src/command_reader/pwsh/scanner_tests_s9.rs` | Test-only: regression tests for the fuzz counterexamples of round 7. |
| `crates/nucleos-base/src/commands.rs` | Lists the slash commands a conversation can offer, read from the project's, the user's and installed plugins' command folders with a bounded walk. Knows nothing about running one. |
| `crates/nucleos-base/src/detect.rs` | Detects what a folder being added already holds (git history, commands, way of working) and proposes a gate command and test map. Never writes to the project. |
| `crates/nucleos-base/src/feed.rs` | Best-effort activity feed, global and per project, with the day timeline and the owner's read marker. Writers pass a line's `subject` explicitly; nothing reads the feed to make a decision. |
| `crates/nucleos-base/src/gate.rs` | Runs a project's gate command over a finished worktree under a deadline and output ceiling, reporting `Passed`, `Failed` (code is broken) or `Errored` (not measured). |
| `crates/nucleos-base/src/gate_trunk.rs` | Checks whether a gate script matches the trunk or the branch's merge-base, so a lagging branch is not treated as tampered; any git failure refuses. |
| `crates/nucleos-base/src/handoff.rs` | Context handoffs recorded as an auditable event plus a successor run, so a run that hit context pressure can be shown to have continued rather than having its past rewritten. Never rewrites an existing run's history. |
| `crates/nucleos-base/src/inspect.rs` | Read-only project inspection (`ls`/`cat`/`grep`/`diff`) rooted at a project's stored `project_root`, with `safe_join` rejecting any path outside it. Never writes, and never resolves a root itself — that comes from `autopilot_state`. |
| `crates/nucleos-base/src/instance_lock.rs` | One process per data directory: an exclusive OS lock on `nucleos.lock`, taken by the daemon and the offline CLIs before touching the database. The file is never removed. |
| `crates/nucleos-base/src/join.rs` | `join::all`: awaits futures concurrently without spawning or timeouts. Outputs come back in input order, which callers depend on. |
| `crates/nucleos-base/src/keep_awake.rs` | Holds off OS sleep while work runs: one inhibitor tied to the daemon's life (`SetThreadExecutionState`, `caffeinate -w`, `systemd-inhibit`), taken and released by `run_keep_awake_loop` in `shutdown.rs`. |
| `crates/nucleos-base/src/lib.rs` | Root of `nucleos-base`, the bottom crate, holding modules that name nothing above them. `nucleos-core`'s `lib.rs` re-exports each one; the `testkit` feature exposes fixtures upward. |
| `crates/nucleos-base/src/logging.rs` | `tracing` subscriber (rotating daily file + stdout), initialized first to catch a failed startup. |
| `crates/nucleos-base/src/maintenance.rs` | The maintenance lock: one maintenance task at a time, and scheduled steps start only while the shared pool is idle. |
| `crates/nucleos-base/src/maintenance/vacuum.rs` | One bounded incremental-vacuum slice per retention tick, only when the pool is idle and under the maintenance lock. Never switches `auto_vacuum` itself. |
| `crates/nucleos-base/src/mentions.rs` | Lists names under a conversation's working directory to complete an `@`, skipping build output, dependency trees and hidden folders. Separate from `files.rs` on purpose. |
| `crates/nucleos-base/src/notes.rs` | The owner's notes left for a job in flight: the `job_notes` SQL and the pure `render` into a node's prompt. Never a channel an agent can write to; `job.rs` decides delivery. |
| `crates/nucleos-base/src/notify_policy.rs` | The policy of which feed kinds may reach a channel: validation, load, replace and observed kinds. `notify.rs` decides when a notification goes out. |
| `crates/nucleos-base/src/pressure.rs` | Read-only report of how much context window each agent spent per round, as evidence for the owner's decisions about team shape. Writes nothing. |
| `crates/nucleos-base/src/process_tree.rs` | Spawns processes so their whole tree can be killed (process group, or Job object on Windows) and kills it. |
| `crates/nucleos-base/src/project_exit.rs` | Removes a project from the roster and, as a separate act, from disk: the tables a history wipe clears, the delete guards and the recursive removal. |
| `crates/nucleos-base/src/prompt_budget.rs` | **Pure.** Estimates what the daemon's own parts of a run's prompt cost and the residual against the CLI's total. The residual is never split further. |
| `crates/nucleos-base/src/recurrence.rs` | Recurring-event expansion. (Row added when master's modules met this map.) |
| `crates/nucleos-base/src/router_client.rs` | Typed HTTP client for the llm-router's route-only API. The request sends only the router's schema fields and omits empty ones, since an unknown field is a 400. |
| `crates/nucleos-base/src/search.rs` | **Pure.** Turns a person's words into an FTS5 query with every term quoted as a literal; the one shared function for all callers. |
| `crates/nucleos-base/src/secrets.rs` | Thin OS-Credential-Manager wrapper — no home-grown crypto. |
| `crates/nucleos-base/src/storage.rs` | SQLite pool + WAL + `sqlx::migrate!`. Knows the storage *mechanism* only — never a table's meaning. |
| `crates/nucleos-base/src/storage/load.rs` | DB load instrumentation: write-lock hold guard, acquire histogram, per-site locked/timeout counters, health JSON. |
| `crates/nucleos-base/src/supervise.rs` | **Pure.** The decisions of `--supervise` over exit codes and durations: how an exit is read (clean, deliberate stop, port busy, failure), how long to pause and when to give up. Only a real failure is restarted; a deliberate stop stays stopped. No spawning, waiting or sleeping. |
| `crates/nucleos-base/src/team_notes.rs` | Notes between members of a department: the `team_notes` SQL and prompt `render`. Writing is `WritesOwn` and reading one taints; address by `agents.id`; `team.rs` decides delivery. |
| `crates/nucleos-base/src/test_select.rs` | Which groups of a project's test map a set of changed paths activates: the four rules in order, `select` templates filled with `./`-prefixed paths, and `vet`, which decides which agent-supplied paths may become arguments. Pure apart from `vet`; runs nothing. |
| `crates/nucleos-base/src/testdb.rs` | Test-only database fixtures: run migrations up to a version, insert rows, then apply the rest, so data migrations can be tested. |
| `crates/nucleos-base/src/tests_map.rs` | The project's test map `nucleos.tests.yaml`: format, validation, path matcher and `load`. Reads and checks only; runs and writes nothing. |
| `crates/nucleos-base/src/token_store.rs` | Where the daemon token lives (OS credential store, or an opt-in file); every reader goes through it. Mirrored in `shell/src-tauri/src/token_store.rs`. |
| `crates/nucleos-base/src/transcribe.rs` | The speech-to-text boundary: the `Transcriber` trait, the command-spawning and fake implementations, and the guard that deletes the temp recording. |
| `crates/nucleos-base/src/trust.rs` | **Pure.** Decides whether a web page's text reaches a privileged agent raw or quarantined. Trust never travels up through a redirect. |
| `crates/nucleos-base/src/verify_sched.rs` | **Pure.** Picks the next verification unit to start by priority, project fairness and FIFO; a head that does not fit blocks the queue. `reserve_filter` first drops the candidates that would take a unit reserved for another project with demand. |
| `crates/nucleos-base/src/wake.rs` | Process-wide change hints per topic over `watch` channels. A hint carries no data and may be spurious; the database stays the source of truth. |
| `crates/nucleos-base/src/warm.rs` | Per-worktree and per-project warm state for verification units under `<root>/warm/`; nothing touches a path outside it. |
| `crates/nucleos-base/src/web_client.rs` | Typed HTTP client for the web sidecar's loopback API, used by handlers and (later) by pillars, so `web.rs` never learns that the sidecar speaks HTTP. This is the núcleo's whole relationship with the internet: the daemon itself opens no connection off this machine. |
| `crates/nucleos-base/src/write_latency.rs` | Rolling percentile of SQLite write latencies, the adaptive write-queue wait derived from it (config-driven min/max bounds) and the `congested()`/`backoff()` hints periodic writers use to skip a tick. |
| `daemon_client.rs` | Parent of `daemon_client/`. Typed HTTP client for the local daemon API, used by the MCP stdio process. The one place that answers the daemon's port and URL; derive addresses from here. |
| `daemon_client/backlog.rs` | The spec-backlog verbs: `spec_backlog` (with its `status`/`spec_id`/`full` filters) and `spec_finish_cancel`. |
| `daemon_client/browser.rs` | The browser agent verbs (`browser_open`, snapshot, act, look, handoff, close). |
| `daemon_client/delivery.rs` | The code-delivery verbs: the git queue (`vcs_request`, `vcs_ticket`), GitHub, and verify. |
| `daemon_client/nodes.rs` | The work-node verbs (`node_open`, `node_update`, `node_close`, `node_tree`, `node_active`) over `/nodes`. |
| `daemon_client/trees.rs` | The tree-job verbs (`tree_launch`, `tree_branch_start`,...), the spec backlog and wait-advice routes. |
| `data_dir.rs` | Where this process's database lives (`NUCLEOS_DATA_DIR` or the default), shared by startup, the settings recovery CLI and the classifier so all look at the same file. |
| `db/mod.rs` | Parent of `db/`: the database-backed repositories that are not tied to a feature module. |
| `db/sandbox_units.rs` | The `sandbox_units` table: a unit id bound for life to a pool account name (bound or quarantined). Idempotent bind, release, lookup, list, mark quarantined and startup reconcile. |
| `decision_events/detector.rs` | Appends the difference between `decisions` and their last events, on a kick or periodic sweep, and runs the retention prune. Imports no action module. |
| `decision_events/kick.rs` | The wake-ups: `notify` (run the detector now, called by the decision writers after commit) and `publish`/`subscribe` (a `watch` of the latest `seq` for long-poll readers). |
| `decision_events/mod.rs` | The decision trigger: an append-only log of `decision.created` / `decision.answered` (migration 0422) and named subscriber cursors. Documents the subscriber contract (at-least-once, advance after handling) and the invariant that the trigger knows no action. Re-exports `Event`, `Filter`, `Page`. |
| `decision_events/store.rs` | SQL of the log and cursors: `read_since` with `Filter` (`owner_only`, `kinds`), `wait_for_events`, `cursor`/`advance` (never backwards), and `prune` (30 days and the newest 5000, never above a live subscriber cursor, keeps the last `created` of a live decision). |
| `decision_events/tests.rs` | Tests of the detector (created, answered, reopen, bypassing UPDATE, idempotence, obsolete), the filters, cursors, long-poll wake-up and retention. |
| `devtime.rs` | The devtime ingestion cycle and periodic loop: reads transcripts from their stored offsets, applies events, rebuilds lanes and closes due action outcomes. Owns no SQL or parse rule. |
| `devtime/account.rs` | PURE resolver: transcript path + account list -> the Claude account whose config dir holds it (NULL locator = default dir); None when unknown. |
| `devtime/actions.rs` | Parent of `devtime/actions/`. The automatic actions' decision step, wired into the ingest cycle and writing `devtime_shadow`. Carries ids, counts and durations, never message text. |
| `devtime/actions/deliver.rs` | Live delivery: turns `live` `propose` fires into `proposals` rows and returns inject summary lines. Shadow rows and demoted pairs deliver nothing. |
| `devtime/actions/fit_report.rs` | Read-only shadow-to-live promotion report of the three context-fit action pairs; the owner promotes. |
| `devtime/actions/holdout.rs` | **Pure.** The control group of a live action pair: deterministically turns a share of live fires into shadow fires, which rollback reads as the control. |
| `devtime/actions/inject.rs` | Fixtures for the `inject` decision (search bursts, long foreground commands); the function itself is `decide_inject` in the parent. Tests only. |
| `devtime/actions/outcome.rs` | Closes due `pending` `inject` rows in `devtime_shadow` to `hit`, `miss` or `void` from the session's findings and attempt marks (`close_inject_outcomes`) and, beside it, the due `propose` rows (`close_propose_outcomes`). |
| `devtime/actions/propose.rs` | The pure `propose` decision (`decide_propose`) for cross-session findings (a command sequence or failure that recurs across sessions), with its `CrossCandidate` and `ProposeState` inputs. |
| `devtime/actions/report.rs` | The shadow-to-live promotion report of one `(action, rule)` pair (`action_promotion_report`): the five criteria with their counts, rates and ms figures, and a `ready` signal; read-only, the owner promotes. |
| `devtime/actions/rollback.rs` | Automatic rollback of a live `(action, rule)` pair to `shadow`, called from the ingest loop, and the re-entry guard used by the owner's promotion. |
| `devtime/actions/router_outcome.rs` | Pure mapping of a session's attempt marks to the llm-router outcome of one `decision_id`; `not_measured` and runs with no decision report nothing. |
| `devtime/actions/run_end.rs` | The run-end report: registers `state::DEVTIME_RUN_END` at startup, reads the session's marks and reports them detached. |
| `devtime/actions/summary.rs` | The short per-project top-leaks summary: answered by the summary route and appended to an app chat's system prompt. |
| `devtime/lanes.rs` | PURE: a session's devtime rows → spans per lane (main, agent:<id>, bg:<id>) that partition each lane's wall time, with the gap precedence wait_background > wait_human (≤ idle) > idle. No I/O. |
| `devtime/map.rs` | Maps a transcript's cwd to a rostered project, including linked worktrees; daemon worktrees are skipped unless the run is bound to a tree node. Never guesses. |
| `devtime/parse.rs` | Parent of `devtime/parse/`. PURE: one transcript line → typed devtime event (usage, tool uses/results, prompts, interrupts, notifications, compaction) with closed error tokens and command fingerprints; never keeps message, file or error text. Also strips a line to structure for fixtures. |
| `devtime/parse/strip.rs` | Stripping a transcript line to its structure, for fixtures (`strip_to_structure`). |
| `devtime/precision.rs` | Per-rule precision from feedback marks, phase-2 eligibility, base rates, and the mark API (endpoint in SP4). |
| `devtime/rules.rs` | Parent of `devtime/rules/`. The devtime rule engine: rule registry (rules as data: id, version, levers, level, waste), per-session facts, family dispatch with panic isolation, span/attempt projection, rules_version fingerprint, and the per-cycle rules pass. Owns no SQL. |
| `devtime/rules/a.rs` | Rule family A: verification and rework loops, background and subagent failures, and the three-valued verification verdicts. Reads session facts; writes nothing. |
| `devtime/rules/b.rs` | Rule family B: repeated and avoidable failures (precision, project and environment knowledge, estimation, machine, permissions). Reads session facts; writes nothing. |
| `devtime/rules/c.rs` | Rule family C: spec and clarity (lost direction, corrections, reverted work); its fourth rule is deferred and never emitted. Reads session facts; writes nothing. |
| `devtime/rules/cmd.rs` | PURE: test/build/lint/mutating command recognition (base list + per-project extras from devtime.yaml), subagent roles, external/code path matching. |
| `devtime/rules/dctx.rs` | Rule family D, context group (THRASH, FLAILING, UNVERIFIED, LATE SCOPE and others): path and sequence rules over reads, edits and files. Reads session facts; writes nothing. |
| `devtime/rules/dflow.rs` | Rule family D, flow group: duration, parallelism, reference and model rules. Reads session facts; writes nothing. |
| `devtime/rules/f.rs` | Rule family F: command sequences and failures that recur across the sessions of one project. PURE over the rows `devtime_store` returns. |
| `devtime/rules/facts.rs` | Per-session facts used by the development-time rules. |
| `devtime/rules/fixture.rs` | Tests only: compact session-script DSL that builds devtime rows, spans and rule facts. |
| `devtime/rules/pass.rs` | The per-cycle development-time rules pass. |
| `devtime/rules/project.rs` | Projection of findings onto spans and attempts. |
| `devtime/scan.rs` | Transcript keys for `devtime_files`: `path_key` (re-exported as `devtime::path_key`), the mtime text and the unchanged-file check that lets a cycle skip a transcript. Writes nothing. |
| `devtime/store.rs` | Parent of `devtime/store/`. The only SQL for the devtime tables, including the rule engine's. Knows no transcript format and no lane rule. |
| `devtime/store/agent_attempts.rs` | Metric 10's read: agent attempts whose start falls in a half-open window, with their outcome, background status, mark verdict and duration, for one project or all; selects no id. Read-only. |
| `devtime/store/attempt_failures.rs` | Metric 7's read: the window's tool attempts grouped by tool, program, outcome and failure class (background failures from `bg_status`), scoped through `devtime_sessions`. Read-only. |
| `devtime/store/reads.rs` | The analytics reads of the devtime tables: span time clipped to a window and split at UTC midnight, tokens and turns per day, session and finding counts, the findings page with its standing mark. Read-only. |
| `devtime/store/rules.rs` | The rules read/write model: findings, cross-session comparisons, feedback, rates and turn statistics. |
| `devtime/store/shadow.rs` | The SQL of `devtime_shadow` (what each action decided, why, and the human's outcome) and `devtime_action_state` (per-action, per-rule mode), plus their closed vocabularies. No message text. |
| `devtime/store/shadow/queries.rs` | The outcome step's read queries over findings, attempt marks and proposals, and `prune_closed_before` (the 180-day retention delete of closed shadow rows). Re-exported by `shadow.rs`. |
| `devtime/store/shadow/tests.rs` | Tests of the shadow retention prune (mounted from `shadow.rs` as `prune_tests`). |
| `devtime/store/turn_stat_window.rs` | Metric 9's read: stored per-turn stats whose start falls in a half-open window, for one project or all. Read-only. |
| `devtime/unexplained.rs` | PURE per-turn active/explained time and the listing of slow turns no rule explains. |
| `devtime/walk.rs` | Transcript discovery for the ingest cycle, read-only: `walk` lists main and `subagents/agent-<id>` transcripts under the projects dir (`Found`, with the agent meta link unless `settled_links` holds it), and `CwdCache` memoises the first `cwd` in a transcript's head. |
| `distill.rs` | Parent of `distill/`. A durable queue of closed jobs and runs, and the worker that reads one's text, asks the configured brain once, and writes project-scoped learnings through `knowledge`'s doors. Never writes `observations` or `generator`; never logs a dossier or an answer. |
| `distill/chats.rs` | Conversations as a distiller source: scope ids, exchange windows, queuing idle chats, ingestion and processing into candidates. Never ingests past chats by itself. |
| `distill/extract.rs` | **Pure.** The extraction steps: the dossier, the extraction prompt and its schema, strict parsing of the answer (`parse_items`), the layer-to-door mapping and the retry backoff. |
| `distill/generalise.rs` | The daily pass that groups look-alike distilled rows and proposes one general lesson per group. Owner notes are model context only, never quoted or stored. |
| `distill/generalise/plan.rs` | **Pure.** Subjects (job/chat/week/note), `scope_for` (reach and `about` in code), group memory and novelty order, the seal and its backoff. |
| `distill/generalise/tests.rs` | Shared fixtures and the pass's tests. |
| `distill/known.rs` | The titles the distiller already knows about a project (live lessons and thrown-away ones), handed to the model so it is not asked to repeat them. |
| `distill/model.rs` | The distiller's brain: which model the worker asks (cloud, local or openrouter), persisted, and the choosing logic `distill::run_distill_loop` reads every tick. |
| `distill/origin.rs` | Where a distilled `knowledge` row came from: its `distill_cause`, which `knowledge::Known` does not carry, served read-only to /learned. |
| `distill/sources.rs` | The distiller's per-source switches, the chat history cut and the owner-only `/config/distiller-sources` handlers. |
| `distill/team.rs` | Team runs as a source of learning: a run that ends (or whose refusal lands late) leaves one `team_run_ended` row in the queue, keyed by `team_run_id`, with `project_id = ''`. |
| `distill/team/tests.rs` | The team source's tests. |
| `distill/tree.rs` | Tree, parked-decision, recovered-branch and landed-branch triggers that queue distillation in `distill_queue`, plus the pre-filter and volume caps that keep model calls few. |
| `distill/tree_dossier.rs` | **Pure.** Builds the dossier text of a finished tree: blocks cut by priority, clipped per block and scrubbed. |
| `distill/tree_gather.rs` | Gathers the facts of a finished tree or merge request (node handoffs, answered decisions, failed verifications, last run messages, diff stat and commit subjects) into the dossier blocks. |
| `distill/tree_worker.rs` | The worker half of the tree and land causes: what happens to a claimed tree or branch queue row once `process_one_with` hands it over. |
| `distill/week.rs` | The weekly calendar cause: queues one row per ISO week and writes the model's episodic items as `observed` rows. Reads only the calendar and contact roster, never notes or themes. |
| `distill/write.rs` | Writes what the distiller extracted: the items of one queue row go through the knowledge doors (record, trial or propose) in one transaction after the dedup and tombstone checks, and the row is closed with them; also the read-only tombstone question the area admission asks. |
| `door.rs` | The pieces of the HTTP layer the library itself calls or tests against (`uncancellable`, `refusal`, the knowledge endpoints and others); `http.rs` routes to them. |
| `embed.rs` | Local (Ollama) embeddings of knowledge rows: the client behind a trait, f32 blobs and cosine, the backfill and the nearest-row query. Never logs a text or a vector. |
| `embed/cluster.rs` | **Pure.** The one deterministic vector grouping (seed-anchored, inclusive cosine threshold, no chaining) shared by the generalisation pass and the themes. |
| `embed/model.rs` | Which Ollama model embeds knowledge rows: the owner's choice persisted in `schema_meta` over the yaml default, `/config/embedding`, and the reinstall plus nudge that swaps it without a restart. |
| `engines.rs` | The engine table, one row per engine (id, transport, probe, runner constructor), that engine enums and lists derive from. An unknown runner string collapses to `claude`. |
| `engines/adapters/capabilities.rs` | `EngineCapabilities`, `Support`, `HookWiring` and `WireRefusal`. |
| `engines/adapters/claude/account.rs` | The Claude account adapter (re-exported as `accounts::adapters::claude`). |
| `engines/adapters/claude/args.rs` | The Claude CLI's argument list: built-in tools, subagents, `cli_args` and the denied tools. |
| `engines/adapters/claude/engine.rs` | The Claude execution adapter: every capability on, hook wiring as settings entries, config dir `.claude`. |
| `engines/adapters/claude/fleet/fixture.rs` | `#[cfg(test)]` tempdir Claude home, jsonl line builders and a `FakeProbe`. |
| `engines/adapters/claude/fleet/mod.rs` | Claude Code as a fleet `AgentSource`: discovers live sessions and subagents incrementally and caches them. All blocking IO runs in `spawn_blocking`. |
| `engines/adapters/claude/fleet/record.rs` | PURE: one Claude transcript line to `TranscriptEntry`s (thinking dropped, tool results summarized by the shape of `toolUseResult`), context tokens / model / cost, and the closed-versus-open turn mark. No IO, no clock. |
| `engines/adapters/claude/fleet/session.rs` | `sessions/<pid>.json` and `agent-*.meta.json` parsing (only identity fields required) and `ProcessProbe`: Windows compares the creation FILETIME with `procStart`, unix checks pid existence only. |
| `engines/adapters/claude/mod.rs` | The Claude adapter home: module declarations only. |
| `engines/adapters/claude/parse.rs` | `claude -p --output-format stream-json` lines as `EngineEvent`s, with fixture tests. |
| `engines/adapters/codex/account.rs` | The Codex account adapter (re-exported as `accounts::adapters::codex`). |
| `engines/adapters/codex/engine.rs` | The Codex execution adapter: its narrower capabilities, pretool hook from 0.166.0, wiring refusals, config dir `.codex`. |
| `engines/adapters/codex/fleet.rs` | Fleet live tree: the Codex CLI `AgentSource` over `~/.codex/sessions` rollouts — record-to-terminal-line mapping shared by lines and transcript, head and tail fact readers, an incremental directory/file cache, the liveness rule and paged transcripts. |
| `engines/adapters/codex/gate_wrapper.rs` | The Codex hook wrapper for the node gate: `gate_hook_override(post)` builds the one `-c hooks.PreToolUse`/`PostToolUse` value holding an sh script and a PowerShell script that post the call to `/hooks/node-gate` and exit 0 only on `allow`, else 2. |
| `engines/adapters/codex/mod.rs` | The Codex adapter home: module declarations only. |
| `engines/adapters/codex/parse.rs` | `codex exec --json` lines as `EngineEvent`s, with fixture tests. |
| `engines/adapters/codex/probe.rs` | The installed Codex CLI's version: `parse_codex_version`, `probe_codex` (`codex --version`, 20 s timeout), a cached `Probe` with `refresh`, and `pretool_supported` (pretool hook from 0.166.0, fails closed). |
| `engines/adapters/codex/runner.rs` | The Codex CLI backend: its arguments, MCP overrides, staged images, usage and `CodexCliRunner`. Parent of `engines/adapters/codex/runner/`. |
| `engines/adapters/codex/runner/mcp.rs` | The Codex CLI's MCP surface: `codex_mcp_overrides`, the registry servers' environment (`codex_mcp_env` and its denylist), and the deny matcher, deny hook and disabled features of an `McpOnly` turn. Re-exported from `codex`. |
| `engines/adapters/codex/runner/rollout.rs` | Reads the Codex CLI's context occupancy from its rollout file, because the stream's `turn.completed` is the session total. Re-exported from `codex`. |
| `engines/adapters/engine_facts.rs` | Per-engine facts the core asks by engine id instead of branching on a name (the `engine_names` guard): whether `input_tokens` includes the cache, whether the node gate can wait for the owner, whether it must apply the role table, and the Codex config directory (`$CODEX_HOME` or `~/.codex`). |
| `engines/adapters/mod.rs` | Per-engine adapter homes: capabilities and the open registry. The fleet adapters in this tree compile in the app crate through `#[path]` in `fleet.rs`. |
| `engines/agy.rs` | The agy (Antigravity CLI) engine: the unsupported-use `WARNING` and its `WARNING_VERSION`, `enabled()` (the one reader of the opt-in document, false on any read error), `installed()` and `runner()`. |
| `engines/agy_setting.rs` | The `agy` settings document, `AgyDoc { enabled, acknowledged_warning_version }`; `finish` refuses `enabled` without the current warning version, so no door stores an unacknowledged opt-in. |
| `engines/choice.rs` | Which engine runs a node: override role > override all > project role > project all > `Auto`. An unknown runner is an error, never a fallback. |
| `engines/events.rs` | `EngineEvent`, the normalised vocabulary of an engine's stream, and the minimum contract each adapter's `parse` keeps. |
| `engines/fold.rs` | What the stream consumers ask of normalised events: `context_fill`, `context_fill_or_session`, `compacted` and `rate_limited`, each reading `adapters::parse_line(engine, line)` so one parser serves every consumer. |
| `engines_descriptor.rs` | The engine descriptor as data (binary, config var, settings flag, domains) in the `engine_descriptors` machine settings document; refuses one under a sandbox grant, and `builtin()` holds claude and codex. |
| `engines_unit_config.rs` | The config dir of one unit (run or chat) outside the working tree, named by the engine's adapter: paths of the settings file, hook script and MCP config, and the writers that go through the sandbox crossing. |
| `execution.rs` | Parent of `execution/`: running work — `admission.rs`, `runs.rs`, `runner.rs`, `run_stop.rs`, `run_diff.rs`, `job.rs`, `concurrency.rs`, `capacity_reserve.rs`, `scheduler.rs`, `worktree.rs`, `vcs.rs`, `land.rs`, `git_exec.rs`, `collision.rs`, `wave.rs`, `output_filter.rs`. Only `pub mod` lines. |
| `execution/admission.rs` | The admission book: an in-memory FIFO bound on how many heavy shell commands the machine launches at once, sized from the core count or `verify.yaml`, failing open when missing or disabled. |
| `execution/admission/heavy.rs` | PURE: decides which shell tool call is heavy and what it weighs in the admission book (`weight_of_call`); only `Bash` and `PowerShell` count, and it decides nothing about waiting. |
| `execution/capacity_auto.rs` | Auto capacity limits, daemon side: a concurrency number in mode `auto` floats from its configured floor up to the hardware ceiling following the broker's slack in `headroom.json`, and any failure answers the fixed value. |
| `execution/capacity_auto/speed.rs` | The `speed.yaml` numbers in mode `auto` (`tree.max_live_branches_mode`, `max_live_mode`): per-project keys fed to the same tick, readers that answer the configured value unless `auto`, never below it; `floor_gb` keeps no mode. |
| `execution/capacity_auto/speed/tests.rs` | Test-only: default `fixed`, mode parsing, root keys, auto rise/fall on a local `Live`, `floor_gb` still refusing in auto. |
| `execution/capacity_auto/tests.rs` | Test-only: the shared vectors, snapshot fallbacks, auto on a fake snapshot, and the default-`fixed` migration. |
| `execution/capacity_reserve.rs` | Reserved capacity per project: the `reserved_slots`/`reserved_gates` columns, the cap/clamp/unmet computation over projects with demand, the validated write, and the `capacity.reserve` view shown by `tree_status` and the autopilot state. |
| `execution/collision.rs` | Best-effort warning that two live worktrees of a project touch the same files, keeping declared intent and observed fact separate. |
| `execution/collision/pace.rs` | Pacing of the collision hot loop's git measurements: a rotating cursor (every tree gets measured, not the same first 16), a HEAD+index fingerprint skip for unchanged trees, and an in-flight registry so a timed-out measurement is not relaunched while the old one still runs. Tests included. |
| `execution/concurrency.rs` | Numbered concurrency slots bounding autonomous work per project and machine; claiming is an `INSERT` on the primary key, so the database is the lock. Admission's last step refuses a `Start` that would take a slot reserved for another project (`NoRoom::Reserved`). |
| `execution/git_exec.rs` | Parent of `execution/git_exec/`. Runs queued git operations in the daemon's integration worktree and answers `repo_key`. When to run and how results are recorded is `vcs.rs`. |
| `execution/git_exec/changed.rs` | Which files a commit or a branch changed. Read-only; used by the task claims: the postgate's `hint_paths` and the land gate's changed-file set. |
| `execution/git_exec/clean_move.rs` | Classifies how master moved since a resolution's base (`MasterDelta`: `Unmoved`, `Files`, `Wide` over `DELTA_CAP`), so a branch that merges cleanly onto a later master is re-checked only on the files master touched. |
| `execution/git_exec/compute.rs` | Computing a merge or a revert in the integration worktree, and the line-ending note that explains a conflict. |
| `execution/git_exec/discard.rs` | `Op::Discard`: the refusals, the snapshot under `refs/nucleos/discarded/`, then removal of the branch and/or worktree. |
| `execution/git_exec/executor.rs` | `GitExecutor`, the queue's executor, and the merge gate it runs before publishing. |
| `execution/git_exec/fixture.rs` | Test support: builds the one-commit test repository (`seed.txt`, identity written into `.git/config`) in three git spawns the first time and zero afterwards (a keyed, race-safe on-disk template copied with `std::fs`), with a per-thread spawn counter. |
| `execution/git_exec/green.rs` | Which published green shas of the post-land gate free a push of the integration branch: the newest one holding the tip, and the newest one behind it that is ahead of the remote. |
| `execution/git_exec/key_gate.rs` | Runs the `unique_keys` detector against git: refuses a queued merge that brings in a new key collision, and answers a tree gate with it before any test. |
| `execution/git_exec/landed.rs` | "Already landed" for single-parent landing commits: the `Landed-Branch` / `Landed-Tip` trailers, `is_landed` / `landing_of` / `landed_base` (ancestry as fallback, nested squashes followed) and `landing_message`. Read-only. |
| `execution/git_exec/map_claims.rs` | Refuses a merge into the integration branch that adds or renames files while the result's `nucleos.tests.yaml` leaves files unclaimed. Runs no tests. |
| `execution/git_exec/map_conflict.rs` | TODO: say what this file is responsible for. |
| `execution/git_exec/map_conflict/tests.rs` | TODO: say what this file is responsible for. |
| `execution/git_exec/marker_scan.rs` | Scanning what a merge brought in for committed conflict markers (ticket #908): reads the whole `git diff -U0` between two commits (not the 8 KiB `output_tail` of `diff --check`) and names the files whose added lines carry a complete `<<<<<<<` / `=======` / `>>>>>>>` block. |
| `execution/git_exec/ops.rs` | The other queued operations: rebase, fetch, branch delete, tag and push. |
| `execution/git_exec/proven.rs` | "Proven in the promoted branch": `promoted_branch`, `proven_in_promoted` (ancestry / `Landed-Tip`, the land record, exact patch equivalence) and `delete_proven_branch`, the only ground for removing a branch automatically. |
| `execution/git_exec/publish.rs` | Publishing a computed result onto the target branch, by update-ref or by fast-forward. |
| `execution/git_exec/repo.rs` | Read-only questions about a repository: toplevel, origin and HEAD, branches, ancestry, first-parent history, the repository key and the current branch. |
| `execution/git_exec/resolution.rs` | Checking a conflict resolution: what it discarded from either side, and which worktree holds a branch. |
| `execution/git_exec/squash.rs` | Which merges are landings (into master/main, the integration branch, or a tree leaf into its parent) and the one single-parent commit each becomes, with its `Landed-*` trailers (the subject is `squash_subject.rs`'s); the landed branch is never rewritten. |
| `execution/git_exec/squash_subject.rs` | The subject of a landing commit, at most 72 characters: the tree's title, else the cleaned work subjects, else its purpose or `Land <branch>`, skipping candidates with Portuguese letters. |
| `execution/git_exec/stale_locks.rs` | Removes stale `*.lock` files (older than two minutes, or thirty for common-directory files while our git runs) and an old `packed-refs.new` before the queue uses a worktree; a failed removal is logged. |
| `execution/git_exec/steps.rs` | Integration steps: runs the project's declared steps on the merged tree in the integration worktree, reports the files each changed, refuses a step that moves HEAD, and makes the one `integrate:` commit on top of the merge. Never decides whether a land runs steps or is gated (`executor.rs`). |
| `execution/git_exec/tests/land_rule.rs` | Tests of the inherited-red land rule of the merge gate: what lands on the integration branch, what is held, and that nothing landed that way is recorded green. |
| `execution/git_exec/transport.rs` | Spawning git under a deadline: the operation budget, the spawn and in-flight counters, stale `index.lock` removal, `run_git` and what a command printed. |
| `execution/git_exec/worktrees.rs` | Preparing the worktrees the queue works in: integration, postgate and fix branches, reset or create, and the outcomes a failure becomes. |
| `execution/job.rs` | Parent of `execution/job/`. The job state machine: runs over one worktree, `plan -> implement*N -> gate -> review`, each with a fresh window. `next_step` is PURE and holds every decision; also owns starting a job (`resolve_start`, `start`). A red gate spends the retry budget before the revert. |
| `execution/job/account_limit.rs` | A job node that died on an account's usage limit: switch to another account now (cold), or park the job until the earliest reset plus a margin; never a blind retry on the exhausted account. |
| `execution/job/agent_launcher.rs` | The launcher for graph nodes that name an `agent:`: asks the shared `resolve_agent_launch`, maps its engines, pin and output shape into the dispatcher's node launch; nodes without `agent:` keep the default protocol-and-body prompt. |
| `execution/job/brakes.rs` | What stops a job that is still allowed to run: budget, lifetime and the other brakes. |
| `execution/job/bridge.rs` | The legacy bridge between the job's `JobView` and the pure graph walker: builds a `WalkState` and `Facts` from a view and reads a walker `Step` back as the old `Next`, so the old decision tables can be run against the seeded autopilot graph. |
| `execution/job/command_node.rs` | Running a command node: the workflow's own shell command in the job's worktree, its exit code and captured output read back as a `CommandResult`, and what follows (continue, fail or park). |
| `execution/job/decide.rs` | The pure half: item and review states, `next_step`, and how a round closes. No database, no worktree, no subprocess. |
| `execution/job/dispatch.rs` | Choosing what runs a node: the node's agent, model and effective timeout resolved into one dispatch decision before a run is spawned. |
| `execution/job/drive.rs` | The loop that drives jobs: `advance`, the council before review, starting items and the tick. |
| `execution/job/engine.rs` | The graph-driven engine: walks the job's effective graph with `next_step` and performs each `Step` (run a node, fan out, merge, wait, halt, finish) against the database and worktree. |
| `execution/job/gate.rs` | Merging an item and gating it: checkpoints, the retry budget, reverts and recording the verdict. |
| `execution/job/ingest.rs` | Reading what finished nodes left behind: reconciling node runs, ingesting a plan or a replan, and opening the next round. |
| `execution/job/landing.rs` | Landing the singleton agent nodes of a bundle graph: validating a finished node's answer, the single retry with the validator's report, and telling the router what became of the run. |
| `execution/job/plan.rs` | The plan a plan node writes: `plan.json`, its items and the dependency graph between them. |
| `execution/job/prompts.rs` | The prompts each node kind is given: spec, plan, replan, implement and review. |
| `execution/job/recorded.rs` | Runs a status write and records one transition for each row it moved, so set-wide and conditional updates reach `state_transitions` the same way single ones do. |
| `execution/job/spawn.rs` | Spawning a node: the worktree, the item claim and provisioning, the loadout, and parking or releasing an item. |
| `execution/job/start.rs` | Starting a job: `resolve_start` (pure) and `start` (writes the row, provisions the worktree). |
| `execution/job/store.rs` | The job rows: loading a view, status writes guarded by compare-and-set, inserting, cancelling, and recovering orphans at startup. |
| `execution/job/tests_account_limit.rs` | Database-level tests of account-aware job retry: switching to another account and parking until the earliest reset. |
| `execution/job/tests_agent_launcher.rs` | Database-level tests of the default agent launcher through a real context. |
| `execution/job/tests_agent_nodes.rs` | Database-level tests of agent nodes: the launcher seam and its refusals, a real run's stage and link, landing, output validation and its single retry, parked approvals. |
| `execution/job/tests_command_nodes.rs` | Database-level tests of command nodes in the job engine. |
| `execution/job/tests_graph_walk.rs` | Database-level tests of the walker as the authority: how a job ends (completed, stuck, unreadable emission), the brakes, loops and pre-upgrade jobs. |
| `execution/job/tests_job_support.rs` | Shared fixtures of the job-engine DB-level tests: graphs, seeded jobs, feed and row readers. |
| `execution/job/tests_plan_landing.rs` | Database-level tests of plan landing and replan in the job engine. |
| `execution/job/tests_start_snapshot.rs` | Database-level tests of the graph snapshot taken at job start. |
| `execution/job/tests_store_migration.rs` | Database-level test of migration 0229, which turns `job_items` into `job_nodes`, on a database filled with old-shaped rows. |
| `execution/job/tests_ungated_checkpoint.rs` | Database-level tests that items passed without a gate are checkpointed, so a revert takes off only the failing item's changes and an item that changed nothing is not called passed. |
| `execution/job/tests_walk_state_parity.rs` | Database-level tests of walk state parity with the legacy reading. |
| `execution/job/views.rs` | The read side the routes serve: job summaries, the live list and one job's detail. |
| `execution/land.rs` | Decides which branch a landing merges into and whether it may be admitted; the only site that builds `Op::Merge`. `vcs.rs` decides when it runs, `git_exec.rs` how. |
| `execution/land/claim_gate.rs` | The land gate of the task claims: a branch whose changed files cross the `guard_paths` of a live, claimed task is refused unless it comes from that task's owner; `hint_paths` only appear in the message. Fail-open: if git or the claims store cannot answer, the landing goes ahead. |
| `execution/land/tree_branch.rs` | Which branches are the feature branch of an unfinished tree job; `delete_refusal` refuses a queued delete of one. Fail-open. |
| `execution/output_filter.rs` | Filtering what a test, check or build command prints before a model reads it: the streaming view (tail plus failure windows), the Bash and PowerShell wrappers, the Codex instruction, the per-run log directory and its pruning. |
| `execution/output_filter/run.rs` | `nucleos-core --filter-run`: the runtime behind the wrappers. Stdin mode (output plus the exit sentinel), PowerShell-spawn and argv modes; keeps a tail-bounded raw log, prints the filtered view and fails open when the log cannot be written. |
| `execution/release_activation.rs` | One-shot activation of the integration/release branch split: refuses while VCS requests, live worktrees, open trees or a running or red postgate exist; creates the integration branch from a source branch, resets the postgate history, and does nothing on a project already switched. |
| `execution/run_diff.rs` | What a run changed: `GET /runs/{id}/diff` and `/diff/file?path=`, diffing the run's `HEAD` against the merge-base with the target branch via `git_read`, with `run_diff`/`run_diff_file` reused by the Waiting builder. |
| `execution/run_stop.rs` | The pure, DB-free half of `GET /runs/{id}/stop` ("why it stopped"): derives the response kind and the timeout verdict (`silence` or `undetermined`) from the run's status and elapsed time, and holds the response types. |
| `execution/runner.rs` | Parent of `execution/runner/`, the núcleo-model boundary: the `CommandRunner` trait with `ClaudeCliRunner` and `FakeCommandRunner`, the per-run turn ceiling, and the loopback Ollama path (`OllamaRunner`, `ollama_chat`). |
| `execution/runner/agy.rs` | The agy CLI backend: `AgyCliRunner`, its argument list, the binary lookup (`agy_program`) and the staging of a long prompt. |
| `execution/runner/auth_watch.rs` | Tells the owner when the credential a CLI spends changes, hits a limit or is refused. Notices only; never changes or forces the credential. |
| `execution/runner/claude.rs` | The Claude CLI backend: `ClaudeCliRunner`. |
| `execution/runner/cli_pids.rs` | What the liveness sweep may ask the OS about a run: which process its CLI is and when the current attempt began. Process-global (the runner is spawned without `AppState` and learns its run only from `NUCLEOS_RUN_ID`), so a released `run_handles` entry is no longer read as "the process is gone". |
| `execution/runner/command.rs` | The `CommandRunner` trait every model backend implements, and the prompt helpers they share. |
| `execution/runner/fake.rs` | The test double for `CommandRunner`, built only for tests and the testkit feature. |
| `execution/runner/fold.rs` | **Pure.** The shared reading of normalised `EngineEvent`s for every engine: open tool calls, turn ends, account signals and missing results. |
| `execution/runner/live.rs` | The live view of a turn read off its stream: tool calls, the plan, details and `live_from_stream`. |
| `execution/runner/local_triage.rs` | Whether a local Ollama model can hold the triage prompt: the context probe and its errors. |
| `execution/runner/ollama.rs` | The Ollama backend: one-shot runs and chats against the loopback API. |
| `execution/runner/request.rs` | What a run is asked to do and what it hands back: exit codes, the turn ceiling, tool policy, permissions, `RunRequest` and `RunOutcome`; and `start_cli`, the one door call the claude, codex and agy runners start their CLI through (a minimal sandbox scope built from the request). |
| `execution/runner/stream.rs` | Single facts read off a run's stream: task events, cache TTL, model, context fill, background tasks and compaction. |
| `execution/runner/turns.rs` | Cutting a long-lived session into turns, and the usage each turn and run reports. |
| `execution/runner/wire.rs` | The Claude CLI's stream-json both ways: the stdin lines a run is fed, the tools it advertises, its reply and how a turn failed. |
| `execution/runs.rs` | Parent of `execution/runs/`. `/runs` handlers and the runs domain, with its own SQL. `run_env` is the one place a launched session's environment is assembled. |
| `execution/runs/api.rs` | The `/runs` request and response shapes, search, and the create/get/tail handlers. |
| `execution/runs/api/agnostic_matrix_tests.rs` | The engine matrix (Codex-only, Claude-only, mixed): tree role pins, phase runners and sandboxes, phase walls and the role table resolve alike on every config. |
| `execution/runs/api/origin_tests.rs` | Tests that `x-nucleos-origin: voice` stamps `runs.origin` on `POST /runs` and nothing else does. |
| `execution/runs/api/pause_tests.rs` | Tests that `POST /runs` is refused for a paused project and accepted again once the pause is cleared. |
| `execution/runs/api/phase_tests.rs` | Tests that `POST /runs` with `phase`, `engine` and `parent_run_id` resolves a hard engine pin, refuses an unknown phase, tags the run and gives it a fleet edge to its caller. |
| `execution/runs/context_given.rs` | What a run was given, read off its stream when it ends: the tool list of the `init` event (`runs.tools_given`) and the input-side tokens of the first assistant turn (`runs.initial_context`), first value wins. |
| `execution/runs/create.rs` | Creating a run row: `create_run_with_policy`, which admits, inserts and provisions the run `entry_points` described. |
| `execution/runs/disk_room.rs` | The free-disk floor a project's volume must clear before another checkout is opened (`no_room_on_disk`, `NUCLEOS_MIN_FREE_DISK_GB`). |
| `execution/runs/entry_points.rs` | What a new run is (`NewRun`, `HarnessRecord`) and the entry points, one per kind of run, that describe it before `create` provisions it. |
| `execution/runs/handoff.rs` | Handing a run over to a successor when its context fills: the handoff prompt, the successor row and the gate before it. |
| `execution/runs/launch_route.rs` | `NodeLaunchRoute`: what a node's launcher asked of the llm-router (runner restriction, engine pin, judged-later flag, effort, Codex profile) and `from_choice`, the route a resolved engine choice implies. |
| `execution/runs/lifecycle.rs` | The end of a run: stop decisions, termination, cancel, orphan reconciliation at startup and transcript retention (whose consolidation sweep is the `Consolidation` hook the daemon passes in). |
| `execution/runs/limit_brake.rs` | Daemon-wide brake on automated claude launches: plan-limit pause, hourly and daily caps and a failure breaker. User turns are exempt, Codex is never gated; fails open. |
| `execution/runs/lineage.rs` | The chain of runs one piece of work went through, as `GET /runs/{id}` serves it, and what the chain is part of (a tree node or a job item). Only `successor_run_id` links define the chain. |
| `execution/runs/policy.rs` | What a run is allowed: its environment, job-node MCP token, untrusted-context marks, tool policy and timeouts. |
| `execution/runs/provisioning.rs` | What a run is handed to start from: `Provisioning` and its payloads (`JobNode`, `JobItem`, `Correction`, `TreeWorktree`). |
| `execution/runs/replica_search.rs` | The `machine` filter of `GET /runs`: another machine's run history read from the central's `replica_rows` (kind `runs`); fields the replica does not carry (prompt, route, chat, job) are empty. Absent, blank or own machine id is the native `search`. |
| `execution/runs/resolution.rs` | `Resolution`, a merge conflict handed to an agent, and `settle_missing_target`, which settles a conflict whose target branch no longer exists. |
| `execution/runs/resume.rs` | Resuming a run: an approved resume, a correction, a verdict, and continuing a paused run. |
| `execution/runs/resume/verify.rs` | Continuing a finished run with the verdict of a verification it asked for: `resume_for_verify`, its refusals and its one transaction. |
| `execution/runs/retention.rs` | Retention of finished `tree_jobs`, closed `work_nodes` and old `verify_runs.output_tail`: in batches, the large JSON columns are emptied past an age and the summary columns the UI lists are kept. |
| `execution/runs/run_events.rs` | The per-run event hub: `Waiter` / `wait_until` sleep on a `Notify` keyed by run id, `wake` is called by the status-transition writers (`spawn.rs` final write, `lifecycle.rs` terminate) after the commit; a 30 s safety poll (`SAFETY_POLL`) covers a missed wake. |
| `execution/runs/run_output.rs` | The one reader of a run's `stdout` / `stderr` (`get`, `get_with_status`, `stdout`, `stderr`, `resolve`, `tail`): reads the `runs` columns today and is where a blob ref (`BlobStore`) will be followed once the ref columns exist. |
| `execution/runs/run_stream.rs` | What a run's output stream leaves behind: the `run_events` rows (`append_run_events`, batched and deduped) and the live context fill, peak and tool list read from it (`mirror_context_fill`, `peak_of`, `tools_of`, `observed_context_fill`). |
| `execution/runs/spawn.rs` | Spawning a run's process: registration, the event stream, the context-fill mirror, and `spawn_run`. |
| `execution/runs/spawn/route_report.rs` | What the router hears when a run's terminal write wins: the run's own outcome, or what devtime's marks verified when nothing else will judge it. |
| `execution/runs/transient.rs` | Transient SQLite faults (locked, pool timed out): detection, bounded retry, and the `_held` feed kind chosen instead of a danger kind. |
| `execution/runs/verify_wake.rs` | Delivers a verification verdict to the run that asked: as a later turn if live, or by resuming it under caps. Settles undeliverable wakes, rearms watchers, and surfaces a continuation's refused calls (tree decision or ticket). |
| `execution/scheduler.rs` | Parent of `execution/scheduler/`. The 30s anacron tick over the cron rules from `config.rs` (`due_rules`): runs through `runs::create_run_inner`, and a window missed past `CATCH_UP_GRACE_MINUTES` demoted to a plan-only shadow run with a re-triage preamble. Defines no rule itself. |
| `execution/scheduler/fire.rs` | Turning a due rule into action: starting a graph job, or judging and running a `command:` rule (with its in-flight guard and output tail), and handing the window back when nothing started. |
| `execution/vcs.rs` | Parent of `execution/vcs/`. The git/`gh` queue, one running operation per repository key, owning `vcs_requests` SQL. Decides when operations run, not permission or how (`git_exec.rs`). |
| `execution/vcs/command.rs` | Shell-command recognition and queueability classification. |
| `execution/vcs/drain.rs` | The VCS executor seam and queue-draining worker. |
| `execution/vcs/fake.rs` | The test-only fake VCS executor. |
| `execution/vcs/queue.rs` | Queue admission, claiming, completion, and outcomes. |
| `execution/vcs/reconcile.rs` | Reconciliation and retention cleanup for interrupted or finished requests. |
| `execution/vcs/repo.rs` | Repository identity and resolution for VCS requests. |
| `execution/vcs/tickets.rs` | Ticket summaries, settlement, dismissal, ownership decisions, and waits. |
| `execution/wave.rs` | Slot leases for the controller's execution waves, renewed by the controller and swept when they lapse, with the `/concurrency/waves` routes. |
| `execution/worktree.rs` | Parent of `execution/worktree/`. Disposable worktree lifecycle and job checkpoints. `checkpoint` has no byte ceiling; `revert_to` runs `clean -fd`, never `-fdx`. |
| `execution/worktree/checkpoint_guard.rs` | Refuses a checkpoint commit that would delete files still on disk or a large share of the tracked tree. |
| `execution/worktree/checkpoint_message.rs` | The commit message of a checkpoint: `nucleos(<id>): <title>` subject, verdict/run/tree lines and a `Nucleos-Checkpoint: gated\|ungated` trailer; `is_checkpoint_message` recognises the trailer and the two legacy subjects. |
| `execution/worktree/gc.rs` | The background collector: GC candidates, `gc_pass`, and reconciling orphaned worktree directories. Removes a tree only past the `proof.rs` gate; aborts a stopped merge/cherry-pick/revert of promoted work and retires a leftover directory's row. |
| `execution/worktree/links.rs` | `link_shell_node_modules`: right after `create_at` adds a tree, links its `shell/node_modules` (junction on Windows, symlink elsewhere) to the project's own so `scripts/gates.sh shell` runs there; non-fatal. `unlink_links` and the gc's by-hand delete remove it before any deletion. |
| `execution/worktree/proof.rs` | The gate of autonomous removal: a worktree goes only when it is clean, with no operation in progress, and its HEAD and branch are proven to be in the promoted branch; otherwise it is kept and reported once (`worktree_kept`). |
| `execution/worktree/rearm.rs` | Arms the sandbox over existing trees: replaces legacy worktrees with per-run unit repos, drops dead base refs and records a tree's pinned account. |
| `execution/worktree/reconcile.rs` | Removes `<project>/.claude/worktrees` dirs that `git worktree list` does not know, have no `.git`, no live owner and are older than the grace (`NUCLEOS_UNREGISTERED_WORKTREE_GRACE_HOURS`, 24 h), unlinking links first. |
| `execution/worktree/registry.rs` | The `worktrees` table rows (`record`, `mark_removed`) and `release` of a rejected proposal's tree, which stays when unproven; its branch goes only when proven in the promoted branch. |
| `execution/worktree/sandbox_checkpoint.rs` | `checkpoint_in_sandbox`: `checkpoint_with_message` run through `sandbox::spawn`, with the forbidden paths (`ai/`, `.claude/`, `AGENTS.md`) kept out of status and add by exclusion pathspecs. |
| `execution/worktree/stranded.rs` | `release_runs_without_a_directory`: releases (cancel + expire its approval, as `registry::release`) every `awaiting_approval` run whose `cwd` no longer exists; run by `run_gc`. |
| `execution/worktree/tree_state.rs` | What state a worktree directory is in, and aborting a dead run's unfinished merge, cherry-pick or revert; state is saved before any forced reset, else the tree is left untouched. |
| `files.rs` | The files folder: attachment names and bytes, the owner's uploads, and the read/move/delete surface the Files tab drives, all kept inside one root by `resolve_within`. A delete moves the entry to a `files-trash/` sibling, restorable by id and purged after 30 days. |
| `fleet.rs` | The live fleet tree: module root, `FleetEnv` and the `sources()` registry that each harness adapter adds one line to. |
| `fleet/book.rs` | The hub's memory as a synchronous state machine: known nodes and when they die, the capped view clients see (50 trees, 500 nodes, `done_omitted`), retention from the root's `ended_at`, pins, rings of recent lines and metrics batches. Takes `now`, returns events; no clock, task or I/O. |
| `fleet/daemon_runs.rs` | Parent of `fleet/daemon_runs/`. The `AgentSource` over the `runs` table: every run the daemon launches, with stop, keyed by the runner's native harness when it has a session id (the one place the runner-to-harness mapping lives). |
| `fleet/daemon_runs/stream.rs` | A run's stdout (the live `RunTails` buffer) as terminal lines: assistant text and tool uses, one-line tool results, reasoning dropped; the synthetic `Final`/`Error` last line of a finished run. |
| `fleet/event.rs` | The `GET /fleet/live` events as one serde enum (`{"t":"snapshot"|"node"|"metrics"|"lines"|"removed"|"heartbeat"}`). |
| `fleet/fuse.rs` | Pure fusion of the live fleet tree: merges equal keys (daemon facts plus harness-adapter lines and labels), picks parent edges by precedence, ignores unknown-parent and cycle edges, and marks a live child under a dead root as lost. |
| `fleet/hub.rs` | `FleetHub`: the single task behind `GET /fleet/live`, started by the first subscriber and stopped by the last. Debounces watcher events, batches and redacts lines, and sends a fresh snapshot to a client that fell behind. |
| `fleet/limits.rs` | Every number of the live fleet tree (watch window, batching, retention, caps, ring, line cut) as a named `pub const`. |
| `fleet/model.rs` | The normalised fleet model handed to the shell: `NodeKey`, `FleetNode`, `NodeMetrics`, the label and line cleaning helpers (`collapse_ws`, `clean_label`, `TermLine`) and the transcript page types. Names no harness. |
| `fleet/route.rs` | `GET /fleet/live` (NDJSON from a hub subscription), `GET /fleet/nodes/{id}/transcript` and `POST`/`DELETE /fleet/pins/{root_id}`. In no `auth.rs` scope table: control token or admin key only. |
| `fleet/run_launch.rs` | Fleet live tree: the `EdgeSource` over "who launched this" — `runs.launched_by_chat_id` (a run points at the chat turn that was speaking) and `chat_tasks.launched_by_run_id` (a Claude Code subagent points at the run that spawned it), each read in one join. |
| `fleet/source.rs` | The adapter contract of the live fleet tree: `AgentSource` and `EdgeSource`, and the `Sighting`, `Offset`, `LinesRead`, `Edge` they exchange, plus `SourceError` / `SourceResult` (their error type; no `anyhow`). The only place a harness's format may be known is behind these traits. |
| `fleet/tail.rs` | Incremental file reading for the fleet adapters: complete lines from an offset (partial last line kept back, truncation restarts at the tail, first sight jumps to the last 64 KB), backwards paging for the full transcript, and `project_of`. |
| `fleet/testkit.rs` | `#[cfg(test)]` builders and fakes (sighting, fake source, fake clock, fake watcher) for the fleet tests. |
| `fleet/watch.rs` | What tells the live fleet hub a file changed: the `WatchFactory` seam and its `notify` implementation (recursive, access events ignored, an empty path meaning "events were lost"). |
| `fleet/work_nodes_edges.rs` | Fleet live tree: the `EdgeSource` over `work_nodes.parent_id`, emitting a parent edge for every candidate `NodeKey` (`claude-code`, `codex-cli`, `daemon`) of each end because the table has no harness column; also the key and retention-window helpers `run_launch.rs` shares. |
| `fts_kinds.rs` | Purge backfill (`fts_kinds_purge`) of `run_events_fts` entries of kinds no search uses (`system`, `stream_event`, `rate_limit_event`); migration 0365 stops indexing them. Finds still-indexed rows through the fts5 docsize table. |
| `git_bash.rs` | Which `bash` a composed command starts with: plain `bash` off Windows, else Git for Windows' `bash.exe` found beside `git.exe` on PATH (fallback `C:/Program Files/Git/bin/bash.exe`), quoted for `gate::split_command`. |
| `governance.rs` | Parent of `governance/`: what an agent may do and spend — `classifier.rs`, `command_kind.rs`, `autopilot.rs`, `triage.rs`, `quote_guard.rs`, `exclusion.rs`, `pii_shadow.rs`, `redact.rs`, `shadow.rs`, `budget.rs`, `priority.rs`, `project_pause.rs`. Only `pub mod` lines. |
| `governance/autopilot.rs` | Per-project `Mode` (off/shadow/active), its activation prerequisites (git repo, onboarded per `onboarding.rs`, registered PreToolUse hook), the kill switches and the project roster. Decides whether a project may act autonomously, not whether an action is safe. |
| `governance/autopilot/devtime_session.rs` | Wires the devtime half of `SessionStart` (every source but `compact`) and holds `core/hooks/devtime_session.py`, which autopilot writes before the settings that name it. |
| `governance/autopilot/hook_timeout.rs` | Raises the timeout of the classifier hook's tool-event entries already on disk to `HOOK_TIMEOUT_SECONDS`, because a call can now wait for admission inside the hook. Only our inner hook, only when its timeout is missing or shorter; nothing else in the entry. |
| `governance/autopilot/refresh.rs` | Re-wires a project that already names this daemon's hook, called for every rostered project when the daemon starts, so a new hook reaches it without anyone pressing a door. Never wires a project for the first time. |
| `governance/autopilot/roster.rs` | The project roster the shell polls: `ProjectSummary` and `project_roster`, one row per autopilot project with its pending work, shadow-exit readiness, WIP brake and last gate verdict, read in a few grouped queries. Re-exported from `autopilot`. |
| `governance/autopilot/stop_timer.rs` | Wires the background half of `Stop` (`asyncRewake`) and writes `core/hooks/stop_timer.py` into its own git-hidden directory under `.claude/hooks/`, before the settings that name it: Python exits 2 on a missing script, and on this entry exit 2 wakes the session. |
| `governance/budget.rs` | The shared autonomy budget: window and hourly spend computed from `runs` against a configurable limit. Fails closed: any read error pauses new starts. Judges whether spend allows a new run, never which run to block. |
| `governance/classifier.rs` | Parent of `governance/classifier/`. Pure lexical action classifier (`classify`): tool, input, cwd and GitHub policy in, `allow`/`deny`/`pending_approval` plus an `action_class` out. No I/O. Every caller (`hooks.rs` twice, `runs.rs` once) must pass the same project's `Policy::for_project`. |
| `governance/classifier/approvable.rs` | **Pure.** Which paths an owner-approved ticket may open (#483): files under `.claude/skills/`, `.claude/agents/` or `.claude/hooks/`, `nucleos.tests.yaml` and `core/hooks/ask_daemon.py` only, normalized the way the classifier reads a write target. |
| `governance/classifier/approval.rs` | The push/merge/deploy approval helpers: which piece of a line hits an approval pattern or command word (`approval_segment`, `text_needs_approval`, `names_approval_command_word`). |
| `governance/classifier/approved_scripts.rs` | PURE: the three repo scripts safe-listed for every mode (`check_invariants.py`, `fix_module_map.py`, `new-migration.py`), bare or through the worktree's own broker, while they match the main checkout's copies; not after a `cd` left the run's directory. |
| `governance/classifier/approved_scripts/tests.rs` | The three safe-listed scripts through the classifier and the leaf self-check form: allowed shapes, near misses, appended chaining/redirects/substitutions, and rewritten copies. |
| `governance/classifier/area.rs` | A conversation's wider area: its project's other checkouts, the system temp dir and, for PowerShell, the variables a line assigns itself. Off unless `within` wraps the call; an unattended run stays confined to its worktree. |
| `governance/classifier/culprit.rs` | `Culprit` (the piece of a parked line that stopped it, and why), `Classification::with_culprit`, and the helpers that name it (`original_segment_text`, `target_of`, `parked_tool`). Re-exported by `classifier.rs`. |
| `governance/classifier/grammar.rs` | PURE: read-only command shapes defined by a grammar rather than a prefix (sed print-by-address, pattern-only `awk`, `uniq`, `git branch` list mode, `python <script> --help`), plus the shared quote-keeping tokenizer `quoted_words`. |
| `governance/classifier/judge_guard.rs` | Judge, network, and inline-code guard helpers. |
| `governance/classifier/leaf_allows.rs` | PURE: safe-list additions that need a shape check rather than a prefix: `date`, `gofmt -l`, `sed -n <line>p`, `git -C <path>` reads, new local branches, a plain `git merge` or `cd`, and shell-edit targets inside the worktree. |
| `governance/classifier/leaf_self_check.rs` | PURE form check of a tree leaf's self-check line (`leaf_self_check_form`: invariant checker, module map fixer, broker-wrapped formatter, optional crate check) and the check that the broker scripts match the main checkout's (`leaf_self_check_scripts_intact`). |
| `governance/classifier/leaf_self_check/tests.rs` | The self-check script trust tests: a tree keeps passing when the trunk moved the broker after the cut, and fails when the leaf edited or committed a change to it. |
| `governance/classifier/node_allows.rs` | PURE: what a tree node (`Unrecognized::TreeNode`) is let through beyond a leaf: its own broker and route-index-gate copies while they match the main checkout's, worktree-confined redirects and `sed -i`/python bodies, a named-remote `git fetch`, and ref-lookup substitutions. |
| `governance/classifier/paths.rs` | Workspace and path-confinement helpers. |
| `governance/classifier/reads.rs` | PURE: read-only shapes needing more than the normalized text: `git -C <dir> <read>` judged on the raw path by `paths::target_lands_inside`, and PowerShell literal-argument reads (`Test-Path`, `Get-ChildItem`, `Select-String`). |
| `governance/classifier/sed_script.rs` | **Pure.** Whether a `sed` invocation can only read and print: an allowed option set (never `-i`/`-f`), then a real parse of the script. `w W r R e F`, an `s` flag `w`/`e`, and anything unparsed refuse. Reads the raw segment, not the normalized one. |
| `governance/classifier/shell_shape.rs` | Shell-text shape and output-safety predicates. |
| `governance/classifier/verify_client.rs` | Recognition of the daemon's own `nucleos-core --verify` / `--verify-ticket` client calls (`is_verify_client_call` and its program-word helpers). |
| `governance/classifier/write_guards.rs` | Write and deletion guard predicates. |
| `governance/command_kind.rs` | PURE: classifies a shell line as `Test`, `Check`, `Build` or `Other` (`recognize`, `kind_of`) by segmenting it and reading program and subcommand off compiled tables. A project extends them with `command_kinds:` in `autopilot.yaml`, checked first. No I/O, no DB. |
| `governance/exclusion.rs` | The `fleet_exclusions` rule (two jobs asked not to run at the same time), the proposal that mints it and the revocation that lifts it. Asking writes no rule: the row appears only once the proposal is approved. Separate from `concurrency.rs`, which answers how much work fits. |
| `governance/pii_shadow.rs` | The shadow sweep: asks the local model which classes of personal data occur in mail subjects, sender names and triage output and writes `pii_observations`. Measurement only: nothing reads the table or redacts because of it. Bounded in count and time. |
| `governance/priority.rs` | The priority policy over a triage class: `adjust` returns a `Decision` carrying both the class and the RULE that decided it, so a verdict can be audited rather than merely read. Pure — it neither classifies nor stores. |
| `governance/project_pause.rs` | The owner's per-project pause: `project_paused`, `set_paused`, `clear_paused`, `list_paused` over `project_pauses`. Its own table, not the scoped kill (the emergency stop); a read error counts as paused at every call site. |
| `governance/quote_guard.rs` | PURE: `quotes(text, sources)` tells whether `text` repeats 8 consecutive normalised words of a source (or a whole short source). The distiller uses it on new learnings against the owner's text; it catches quotation, not paraphrase. |
| `governance/redact.rs` | Pure redaction helper plus the source-scan guard that keeps mail content out of logs. Owns neither log transport nor mail handling. |
| `governance/shadow.rs` | Shadow-mode decision log (`record_decision`), the human-review scoreboard and the promotion-readiness arithmetic (`class_ready`/`promotable`/`shadow_readiness`) read by both the roster and the promote button. Records what the classifier would have done; never allows or blocks a call. |
| `governance/shadow/rollup.rs` | Retention for `shadow_decisions`: `prune` folds raw rows older than 30 days into daily rollup tables and deletes them, one transaction per UTC day. Never prunes a row a person still has to answer. Run hourly from `runs::run_retention_loop`. |
| `governance/triage.rs` | Parent of `governance/triage/`. The email pillar's triage execution machinery: the sandbox a run executes in, and the startup verification that proves its hook barrier is really in force. |
| `governance/triage/prompt.rs` | Turning stored messages into the prompt a triage batch sees (`build_prompt`, `triage_inputs`). |
| `governance/triage/sandbox.rs` | The sandbox a triage run executes in, and the startup check that its hook barrier holds. |
| `health.rs` | Bounded, credential-safe subsystem readiness readout (SQLite, CLI binary, Credential Manager, worktree disk, devtime ingestion and the supervised sidecars), with sidecar rows reporting liveness and slow probes cached off the request path. |
| `health/automations_row.rs` | Child of `health.rs`: the `automations` row, live from `automations::preconditions::current_hits` — `ok` with no hits, `degraded` + `NotConfigured` with `counts` keyed `<project>/<automation>` otherwise (keys interned once, since `counts` holds `&'static str`). |
| `health/settings_row.rs` | Child of `health.rs`: the two rows that read stored settings. `llm_router` plans, grades and probes the stored `router` document; `settings` is a pure red row counting each stored document that is unreadable and served as default. |
| `hooks.rs` | Parent of `hooks/`. The `/hooks/pretooluse-decision` handler: routes every call through `classifier::classify`, records `shadow_decisions`, enforces brakes and grants, turns `pending_approval` into a termination plus a proposal. `pause_for_approval` skips the item (mark first) for a run owning one. |
| `hooks/asks.rs` | Questions a hook puts to a person and waits on: the ask window, the pending table and its answers. |
| `hooks/contexts.rs` | Decisions for the other kinds of caller: the assistant, the council and teams, and the record of a refused action. |
| `hooks/denials.rs` | What follows a denial: counting them, stopping a prober, hard denies, parks and pausing for approval. |
| `hooks/devtime.rs` | The devtime side of the Claude Code hooks; declares and re-exports its parts, and holds `POST /hooks/devtime-summary` (the summary alone, by cwd) and its per-project switch (off by default). |
| `hooks/devtime/session_start.rs` | `POST /hooks/devtime-session` and its per-project opt-in (off by default): the summary and pending deliveries for an opted-in project, empty text otherwise. |
| `hooks/gate.rs` | The engine-neutral node gate: `POST /hooks/node-gate` and `/hooks/node-gate-post` refuse an engine outside `SUPPORTED_ENGINES` and delegate to `pretooluse_decision`/`posttooluse_outcome`; the run comes from the key. `engine_answer` turns a Codex `asking`/`pending_approval` into `deny`. |
| `hooks/judge.rs` | Asking the judge: the per-turn verdict cache, the prompt and the spawned judge run. |
| `hooks/posttool.rs` | The PostToolUse outcome, the policy for an unrecognised context, and when parking would only destroy work. |
| `hooks/pretool.rs` | The PreToolUse decision: `pretooluse_decision` and the one function that walks every rule in order. On an allow it hands a run its ticket notices (`sessions::take_run_notices`) joined with the warn-band hint of `node_context` as `additionalContext`. |
| `hooks/pretool/additive_claims.rs` | The second lift over `self-governing-file` for a tree run: an edit to `nucleos.tests.yaml` passes without an approved ticket when the only change is new existing file paths appended to existing groups, inside the run's fenced paths. Anything else answers `Err`. |
| `hooks/pretool/additive_claims/merge_union.rs` | Merge half of the additive-claims lift: with `MERGE_HEAD` open and markers in `nucleos.tests.yaml`, a resolution passes only as the structural union of `HEAD` and `MERGE_HEAD`. |
| `hooks/pretool/approved_ticket.rs` | The one lift a tree or resolver run has over `self-governing-file` (#483): a file-tool write to a path the owner approved on a ticket bound to the run or its tree, inside the paths its work node declares. Every refusal, lookup errors included, names the condition that failed. |
| `hooks/pretool/approved_ticket/merge_audit.rs` | TODO: say what this file is responsible for. |
| `hooks/pretool/filter_rewrite.rs` | The `--filter-run` rewrite of a recognized test/check/build command of an in-flight run (`filter_rewrite`): best effort, fails open and leaves any other command untouched. |
| `hooks/pretool/generated_context.rs` | The PreToolUse rule that refuses any run's Write/Edit of `memory.md`, `decisions.md` and `memory-archive.md` under the state dir (they are generated from context entries) and names `memory_append` / `decision_append` / `supersedes`; `is_generated_context_file` is the path test. |
| `hooks/pretool/hook_budget.rs` | Bounds each wait of the PreToolUse decision by what is left of `HOOK_BUDGET` (`within` / `bounded`, with a floor per step) and logs the step that ran out or was slow, so a slow probe cannot push the answer past the hook's timeout. `record_shadow` writes on its own task. |
| `hooks/pretool/job_tools.rs` | The PreToolUse branches that let a job node call tools an unattended run is refused: its base tools (`mcp_tools::JOB_NODE_BASE`) and its loadout extras, with `job_id_of`. A `ReadsUntrusted` call is recorded first (failure refuses); an unresolved job or loadout fails closed. |
| `hooks/pretool/leaf_self_check.rs` | The PreToolUse admission of a tree leaf's self-check lines (broker-wrapped formatter, invariant checker and crate check): the classifier's form check, broker scripts identical to the main checkout's, and a `Leaf` caller. Reads `autonomy.leaf_self_check` from `speed.yaml`. |
| `hooks/pretool/leaf_tests.rs` | The refusal of a tree leaf's test line (`cargo test`, bare or through the broker): denied with the rule that replaces it (the gate runs the tests; name red tests in `red_expected`), never counted toward the denial limit. Also holds the hook-level test that a leaf's own-task tools are allowed. |
| `hooks/pretool/node_checkout.rs` | The PreToolUse checkout guard that keeps a node run inside its own worktree (ticket #44): a git command that changes the index, history or working tree of another checkout is refused, with the lexical path helpers it needs. |
| `hooks/pretool/node_context.rs` | The PreToolUse branches that read a node run's context fill: the hint in the warn band, and the forced split that lets a node over its wrap limit do nothing but wind itself down. |
| `hooks/pretool/node_context/loop_warning.rs` | The live loop warning of a tree node's run: counts repeated reads and repeated shell commands per run and, once past the threshold, adds an advisory to the PreToolUse context. Shadow first (`devtime_action_state (inject, CTX)`): records a `context_warning` row only. Never denies. |
| `hooks/pretool/own_merge.rs` | The PreToolUse admission of a tree leaf bringing its tree's feature branch, or the project's integration branch, into its OWN worktree branch. The merge still goes through the queue as a declared one; any other merge, push, deploy and tag keep requiring approval. |
| `hooks/pretool/query_count_tests.rs` | Test-only: bound (AC28) that a warm `Read` costs PreToolUse at most two SQL statements, counted at the driver by a global tracing layer over `sqlx::query` events under a probe span. |
| `hooks/pretool/queued_git.rs` | The PreToolUse admission that hands a run's git operation to the VCS queue and refuses the command naming the request: any queueable operation of a call that would park, a merge alone of an allowed one; a retry names the unfinished request. |
| `hooks/pretool/run_cache.rs` | The per-run cache of what PreToolUse reads about a run: one joined read of the run row, its tree node and the job's `requested` flag, kept 3 s for an in-flight run, keyed by pool and run id. Rules, grants and notices are read fresh. Entries of runs that left `run_handles` are evicted. |
| `hooks/pretool/tests/additive_claims.rs` | Tests of the additive-claims lift: an added path in an existing group is allowed; a new group, a changed command, a removed entry, a path outside the fence, a whole-file rewrite with another change and bad YAML are refused. |
| `hooks/pretool/tests/additive_claims/merge_resolution.rs` | TODO: say what this file is responsible for. |
| `hooks/pretool/tests/approved_scope.rs` | Tests of the owner-approval lift (#483): approval and declared scope together, never-approvable files, and the condition each refusal names. |
| `hooks/pretool/tests/tree_binding.rs` | Tests that an approved ticket claimed or reported by a run of a tree binds for its later runs, released or held, and not across trees, once done, for a session holder, after an explicit release or for a report on an existing ticket; and tests of the migration backfill. |
| `hooks/pretool/web_builtin.rs` | The PreToolUse branch that lets a job node whose agent declares `web` use Claude's `WebFetch`/`WebSearch`, recording the untrusted read first (a failure to record it refuses the call). |
| `hooks/proposals.rs` | Advice on a proposal before it is filed, and telling the council about it. |
| `hooks/rooted.rs` | Deciding for a run rooted in a conversation: its turn, what is allowed there, and `rooted_decision`. |
| `hooks/rules.rs` | The hook payloads and what a decision is read against: the run snapshot, the project's shell and GitHub rules, and the hook's time budget. |
| `hooks/session_git.rs` | Deciding a session's own git operations: whether a queue operation may run, and why not. |
| `hooks/skip.rs` | Putting a job item down: the nodes that may give up, and skipping the item. |
| `hooks/verification.rs` | Watching a run's verification commands and refusing the ones that would fake a pass. |
| `http.rs` | axum router and CORS assembly, the only module that knows the transport is HTTP. Each `http/` child owns a route family with full literal paths (no `nest`); `build_router` merges them and applies `require_token` once. Holds `/health`, `/status`, `/home`, `/daemon/shutdown`, `/webhooks/push`. |
| `http/accounts.rs` | The account pool's routes (`/accounts/*`, `/assistant/chats/{id}/account`). Empty in the skeleton; the HTTP branch fills it in. |
| `http/accounts/choice.rs` | The default account choice for new chats and runs, and a chat's own choice (`auto`, `provider:<p>` or `account:<id>`; a named provider or account must exist). |
| `http/accounts/manage.rs` | Per-account changes: rename, pause, resume, redo login and remove, each fanned out through `startup::accounts_changed`. |
| `http/accounts/tests.rs` | The account routes' tests; none starts a login for a real engine. |
| `http/accounts/token.rs` | Token accounts: `POST /accounts/token` adds a Claude account from a pasted subscription token, `POST /accounts/{id}/token` replaces it. The token goes only to the OS credential store. |
| `http/admin.rs` | API tokens, backups, sidecars, the machine role routes (`/machine`) and the per-pillar config routes (`/api-tokens`, `/backup*`, `/sidecars`, `/config/email`, `/config/distiller*`, `/config/capture`, `/config/embedding`, `/config/secrets*`). Settings documents live in `http/settings.rs`. |
| `http/agents.rs` | Agents, loadouts, presets and model routing (`/agents`, `/loadout/*`, `/presets`, `/models`, `/route`). |
| `http/analytics.rs` | The analytics routes (`/analytics`, `/analytics/quota`, `/projects/{id}/analytics`, and the `/analytics/devtime*` routes): read `days`, refuse anything but 7/30/90 with a 400, 404 a project off the roster, and hand the window to `analytics.rs` / `analytics/devtime.rs`. |
| `http/analytics_pipeline.rs` | The pipeline routes (`/analytics/pipeline`, `/projects/{id}/analytics/pipeline`): `/analytics`' `days` rules (400 outside 7/30/90) and 404, then `analytics_pipeline::build`, whose blocks carry their own errors. |
| `http/archive.rs` | TODO: say what this file is responsible for. |
| `http/areas.rs` | Areas (`/areas`, `/agents/{id}/area`). Owner routes: in no `auth.rs` table, so default-deny leaves them to Control/Admin, like `/knowledge`. |
| `http/brain_folders.rs` | The owner's brain folders: `/brain/folders*` (tree, create, rename/move, delete, visibility, text, events) and the note and lesson folder moves, control token and Admin key only, plus the `brain_*` tools' reads for the assistant scope. |
| `http/brain_folders/tests.rs` | The folder routes' tests, in process: each route, every error code's status, the item moves and that no non-owner scope reaches them. |
| `http/brains.rs` | Which models and tools a conversation can use (`/assistant/models*`, `/assistant/local-model*`, `/assistant/tools`, `/assistant/ide-sessions*`). |
| `http/central.rs` | Central and nodes (`/central/state`, `/central/role`): this daemon's role, control token only; module root of the `/central/*` routes, thin over `central.rs`. |
| `http/central/context.rs` | `GET /central/context?project_uid=&after=&limit=`: one page `{items, head}` of a project's `context_log` for a bound node device (any project, Ruling 11) or the control token; central only. |
| `http/central/handoff.rs` | `GET /central/handoff/export`, `POST /central/handoff/import` and `POST /central/handoff/demote`: the central role handoff bundle. Control token only. |
| `http/central/hello.rs` | `POST /central/hello`: a node device introduces itself; binds `remote_devices.machine_id` once (409 `machine_mismatch` after). |
| `http/central/holder.rs` | `POST /central/holder/move {project_uid, to_machine_id, expected_epoch}`: 200 `HolderView`, 409 `stale_epoch` (with the current holder) or `not_central`, 403 `own_machine_only` (a node device may only name its own machine; the control token any bound one). |
| `http/central/ingest.rs` | `POST /central/ingest` (a bound node device pushes a batch, 2 MiB cap; 409 `protocol_outdated` with the rules) and `GET /central/totals?machine_id=` (control token). |
| `http/central/join.rs` | `POST`/`DELETE /central/join`: this daemon joins a central as a node with a pairing code, or leaves it; control token only. |
| `http/central/machines.rs` | `GET /central/machines` (control token): the machines the metrics screens filter by, this daemon first. |
| `http/central/registry.rs` | `GET /central/registry` (bound node device or control token, central only) and `GET /central/projects` (control token: the central's live registry, or a node's own copy with `synced_at`, `pending` and `outdated`). |
| `http/central/rules.rs` | `GET`/`PUT /central/rules`: the rules the central publishes (protocol window, workflow bundle); control token only, and `PUT` is refused with `not_central` unless the role is `central`. |
| `http/central/take.rs` | `POST /central/projects/{uid}/take` (optionally cloning) and `GET /central/clone-default`: takes a central project to this machine. The control token or an owner device (`require_control_or_owner_device`). |
| `http/chat_edit.rs` | Creating and editing a conversation and its groups (`POST /assistant/chats`, `PATCH /assistant/chats/{chat_id}`, `/assistant/chat-groups*`). |
| `http/chat_transfer.rs` | Moving a chat between machines (`/assistant/chats/{chat_id}/transfer/*` on the origin, `/assistant/chats/import` on the destination; grave routes). Thin: the rules are `chats/transfer.rs`, `chats/transfer_code.rs` and `chats/transfer_package.rs`. |
| `http/chat_turns.rs` | Sending a message and following its turn (`/assistant/message`, `/assistant/turns/*`, `/assistant/{turn_id}/live*`, relay, forward, `/assistant/browser-agents` and chat links). Browser-agent creation re-derives the mother from `RUN_ID_HEADER`, links the child and lets `relay::admit` decide. |
| `http/chats.rs` | Reading a conversation and the state around it (`/assistant/chats*`). |
| `http/chats/builtins.rs` | The state-bearing slash built-ins `/clear`, `/fresh`, `/context`, `/cost`, `/stop` (dispatching config built-ins to `builtins_config.rs`, `/mcp` to `mcp.rs`). Each takes no argument; `/clear` and `/fresh` refuse a busy chat (409). |
| `http/chats/builtins_config.rs` | The configuration slash built-ins `/model`, `/effort`, `/permissions`, `/project`, `/add-dir` and `/budget`, run against the same `patch_chat` rules as the settings UI. |
| `http/chats/command.rs` | `POST /assistant/chats/{chat_id}/command`: runs a typed slash command, answering a card, a control to open, or a prompt sent through `send_expanded_or_queue`. |
| `http/chats/compact.rs` | `/compact [focus]` from the command route: starts the compaction turn through `assistant::compaction::start` (never queued) and maps busy to 409, nothing since the last `/clear` to 400 `nothing_to_compact`. |
| `http/chats/mcp.rs` | The MCP panel of a conversation: `GET /assistant/chats/{id}/mcp`, `PUT\|DELETE .../mcp/{name}` (toggle one server), `/assistant/mcp/servers*` and `POST /assistant/mcp/import`. Builds the `mcp` card data (env names only); a real toggle evicts the live session. Also the `/mcp` command. |
| `http/commands.rs` | A project's commands, rules and limits (`/projects/{id}/commands*`, `/rules`, `/shell-rules`, `/wip-limit`), and its post-merge colour history (`/postgate/transitions`). |
| `http/common.rs` | Query shapes, resolvers and refusals shared by more than one route family. |
| `http/context_fit.rs` | `GET /trees/{id}/context-fit` and `GET /analytics/context-fit?days=N` over `context_fit::store` (both readable with a read-only key). |
| `http/decision_events.rs` | `GET /decisions/events`: long-poll (default, wait max 55s, `last_seq` advances over filtered events, `truncated`) and SSE (`id:`/`data:`, `: ping` every 20s, `Last-Event-ID` = `since`) over `decision_events::store`; filters `since`/`owner_only`/`kind`. Behind `require_token`; in no scope table. |
| `http/email.rs` | Mail, contacts and calendar (`/email/*`, `/contacts/*`, `/calendar/*`). |
| `http/engines.rs` | The acknowledged opt-in of the agy engine (`GET|PUT /engines/agy`): the warning text, the installed probe, and a write that needs `acknowledged: true` to enable. In no scope table of `auth.rs`: control token and Admin key only. |
| `http/files.rs` | The shared files area (`/files/*`). |
| `http/fleet.rs` | Autopilot state, kill switches, quota and fleet capacity (`/autopilot/*`, `/quota`, `/fleet/*`, `/concurrency`, including `PUT /concurrency/reserve/{project}`). |
| `http/fs.rs` | Owner-only directory browsing for a remote browser (`/fs/dirs`), limited to directory names and metadata. |
| `http/git_ops.rs` | Declared git and GitHub operations and land targets (`/projects/{id}/git-ops`, `/github-ops`, `/land-targets`, `/github/*`). |
| `http/hooks.rs` | Claude Code hook decisions (`/hooks/*`). |
| `http/idempotency.rs` | The `Idempotency-Key` middleware of `POST /runs`, `POST /jobs` and `POST /assistant/message`: a repeated key with the same body replays the original 2xx answer, a different body is 422, an in-flight key is 409. In-memory and bounded. |
| `http/judging.rs` | Shadow decisions, judge verdicts and the scoreboard (`/shadow-decisions/*`, `/judge-*`, `/scoreboard`, `/verify/*`). |
| `http/knowledge.rs` | Jobs, knowledge, owner notes and capture requests (`/jobs/*`, `/knowledge/*`, `/owner-notes/*`, `/capture-requests/*`). |
| `http/map.rs` | The project map (`/projects/{id}/map/*`). |
| `http/map_flows.rs` | Declared flows of a project, verified against its code (`/projects/{id}/map/flows`). Read-only. |
| `http/map_states.rs` | The state machines a project's code draws (`/projects/{id}/map/states`). |
| `http/nodes.rs` | The work-node tree routes (`/nodes*`, including `POST /nodes/scope`, the interactive session's fail-open edit fence): thin JSON over `work_nodes` for the control token or an Admin key; a tree run's key reaches only its own node's PATCH and close (`auth::tree_run_admits`). |
| `http/project_pause.rs` | The owner's per-project pause switch: `POST /projects/{id}/pause` (cuts the project's live runs and requeues its verify units through `project_pause::apply`), `POST /projects/{id}/unpause`, `GET /projects/paused`. |
| `http/project_pause/project_pause_tests.rs` | The pause switch end to end: the cut run, the other project left alone, the requeued verify unit, idempotence and the three routes. |
| `http/projects.rs` | The roster: adding, reading and removing projects (`/projects*`). |
| `http/proposals.rs` | Proposals and the waiting queue (`/proposals/*`, `/waiting/*`). |
| `http/relay.rs` | Notifications, PII, voice, web and browser seats (`/notifications/*`, `/pii`, `/voice/*`, `/web/*`, `/browser/*`). |
| `http/remote.rs` | Remote access (`/remote/pair`, `/remote/session`, `/remote/logout`, `/remote/pairing-codes`, `/remote/devices*`, and the gateway-only passkey calls `/remote/passkeys*` and `/remote/step-up`): thin over `remote.rs` and `remote/passkeys.rs`; who reaches which route is decided in `auth::require_token`. |
| `http/repo.rs` | Reading a project's tree (`/projects/{id}/ls`, `/cat`, `/grep`, `/log`, `/diff`…). |
| `http/restart.rs` | `POST /system/restart`: starts the drain and, when running work has settled (or `force`), stops the daemon for a relaunch; a timed-out wait keeps it up. |
| `http/run_queue.rs` | Runs, the vcs queue, worktrees and the feed (`/runs/*`, `/vcs/*`, `/worktrees`, `/feed`). |
| `http/sandbox.rs` | The OS sandbox's state and banner, read-only (`GET /sandbox/status`); no route changes the switch. |
| `http/settings.rs` | Settings documents over HTTP (`/settings*`): index, read, history, PUT with optimistic versioning, rollback. |
| `http/settings/automation_guard.rs` | Child of `http/settings.rs`: refuses (422 `invalid`) a PUT or rollback that enables an automation whose trigger cannot fire, or an `autopilot` write that makes an enabled one impossible; builds the `inert` field of the `automations` read. At the HTTP door only, so import and load never fail. |
| `http/settings/devtime_void_tests.rs` | Test-only: a write or rollback of the `devtime` document voids the pending shadow rows decided under the old thresholds (`thresholds_hash`) and nothing else; the write itself is never in question. |
| `http/stepup.rs` | The device-only ticket-creation door plus gateway-only ticket lookup and consume doors. It names no arbitrary device; the session middleware supplies the ticket owner. |
| `http/tasks.rs` | The HTTP face of `task_claims`: `/tasks/*` per worktree (tools and runs; `/tasks/report` adds a report to a ticket without claiming it), `/projects/{id}/tasks*` for the owner only (hooks and the shell). A project off the roster is "claims unavailable", never a server error. |
| `http/tasks_session.rs` | What `POST /tasks/session` tells one session about tickets: `assigned_tickets` returns the tickets it holds or has a live offer for, with their `ticket_context`, plus the `master-red` line. Other sessions' and parked tickets never appear. Called from `session_step` in `http/tasks.rs`. |
| `http/team.rs` | Council and teams (`/council/*`, `/teams/*`, `/team-*`). |
| `http/themes.rs` | Themes: list, detail with the members resolved, accept, refuse, rename, merge, add and exclude a member. One of the three files allowed to name the theme tables. |
| `http/tree_diff.rs` | `GET /trees/{id}/diff?branch=<name>`: one tree branch against the tree's feature branch as plain `git diff` text (Trees screen "View diff"); `branch` must be a manifest branch of that tree, admin only. |
| `http/tree_overview.rs` | `GET /trees/overview` -> `{ "trees": [TreeOverview] }`, the route over `tree_overview::build`. |
| `http/tuner_changes.rs` | `GET /projects/{id}/tuner-changes`: the parameter writes the tuner made (history rows whose actor is `tuner:*`) over `workflows::param_service`. In no scope table: control token and Admin key only. |
| `http/voice_supervisor.rs` | Voice as supervisor routes (`/voice/supervisor/session`, `/voice/supervisor/turn`), declared from `http/relay.rs` with `#[path]`: thin over `voice_supervisor::session`, rendering the hot set block for the turn. |
| `http/workflow_params.rs` | The owner door for declared workflow parameters over `workflows::param_service`: `/projects/{id}/workflow-params*` (list, set, history, rollback, project mode) and `/workflow-params/{bundle}/{name}/mode` (machine mode). In no scope table: control token and Admin key only. |
| `http/workflows.rs` | Workflows (`/workflows/*`, `/projects/{id}/workflows/*`). |
| `http/workflows/checkout_sync.rs` | `POST /workflows/sync`: finds the project a hand-made checkout belongs to by its repository, materializes the pinned workflows into it, and records the integration branch in local git config (fail-open). |
| `http/workflows/editor_routes.rs` | The visual editor's routes: `GET.../graph/source`, `POST.../graph/validate`, `PUT.../graph` (kill switch, then body paths, revision, validation; overlay cleanup and a feed line after), `POST /workflows/new` and `POST.../copy-to-edit`. Maps `EditError` and `Refused` to statuses. |
| `http_lib.rs` | Root of the `nucleos-http` crate (sources stay in `core/src`): declares `http` and `route_index` and re-exports the four items the daemon binary calls (`build_router`, `remember_home`, `shutdown_requested`, `spawn_exit_watchdog`). |
| `integrations.rs` | Parent of `integrations/`: the outside world — mail (`email.rs`, `mailsend.rs`), `calendar.rs`, `contacts.rs`, `github.rs`, `web.rs`, `webhook.rs`, voice (`voice.rs`, `speak.rs`) and `notify.rs`. Only `pub mod` lines. |
| `integrations/calendar.rs` | The calendar pillar's domain. (Row added when master's modules met this map; see the note at the end of this table.) |
| `integrations/contacts.rs` | Correspondent identity: address normalisation, address-list splitting, inbound/outbound counting, the per-correspondent `Profile`, and merging two identities into one. Knows who you write to; deliberately nothing about what you wrote. |
| `integrations/email.rs` | The email pillar's domain core: ingestion, the noise gate, and the cursor. The only module that touches the `emails` / `email_cursor` tables. |
| `integrations/github.rs` | Parent of `integrations/github/`. The GitHub pillar: `ReadOp`/`ActOp` (a security-boundary partition), `Policy` (from `~/.nucleos/github.yaml`, cut by compiled ceilings config may only narrow; `for_project` adds `project_github_ops` rows) and `execute` (typed requests, `gh` spawn). |
| `integrations/github/ci_ops.rs` | The daemon's own typed `gh` operations for watching a CI run, deliberately outside `Op`/`ReadOp`/`ActOp`: only the daemon (the CI watch of the project automations) calls them, so no tool, proposal or request body can name one. Typed argv through `spawn_gh_argv`, no shell, output capped and redacted. |
| `integrations/github/exec.rs` | GitHub CLI execution, outcomes, proposals and approvals. |
| `integrations/github/gh_map.rs` | The allowlisted gh command forms and their operation mapping. |
| `integrations/github/ops.rs` | GitHub operation types, requests, validation and argv construction. |
| `integrations/github/policy.rs` | GitHub autonomy policy, runtime configuration and policy digests. |
| `integrations/github/types.rs` | Validated GitHub identifier types and project repository discovery. |
| `integrations/mailsend.rs` | Outbound mail submission. (Row added when master's modules met this map.) |
| `integrations/notify.rs` | Notification delivery. (Row added when master's modules met this map.) |
| `integrations/speak.rs` | The núcleo↔TTS boundary: a trait, a real implementation that spawns the operator-configured program under guards and deadlines, and a fake for tests. Mirrors `transcribe.rs`; keeps `voice.rs` ignorant of processes. |
| `integrations/voice.rs` | The voice pillar's domain: hints, the cleanup pass and its fallbacks, chunking, the `voice_captures` SQL, the `/voice/*` handlers and dictation retention. Deliberately not a run: never touches `runs`, `budget.rs`, `wip.rs` or `attention.rs`. |
| `integrations/voice/synthetic.rs` | The voice turn's two-field answer (`voice_speech` aloud, `voice_detail` only on an explicit request) and the synthetic turn: a `runs` row with no owner question for locally generated text, stored by `post_synthetic_turn`. No `POST /voice/speak` exists on purpose. |
| `integrations/voice/turn.rs` | The voice turn accumulator: closing-word and discard-phrase matchers and a pure, clock-injected state machine that appends segments, delivers on the closing word or the 5-minute cap, and abandons after 10 idle minutes. No I/O. |
| `integrations/web.rs` | The web pillar's domain: the `web_pages` cache, FTS5 index, retention, the `/web/*` handlers and the quarantine pass through the local model. The only module touching `web_pages`; `deliver` is the single door from a stored row to text a model sees. |
| `integrations/webhook.rs` | Authenticated push-delivery domain logic: resolves a project/branch against configured repo triggers, durably deduplicates deliveries, then delegates to `repo_trigger.rs`'s shared governance/run-creation path. It does not own HTTP transport or decide endpoint reachability. |
| `judge.rs` | Parent of `judge/`. The autopilot's judge: a model asked to decide one tool call the classifier left open in an autonomous run (not `project_policy::judge`). Pure half: questions, bands, `judge_may_allow`. I/O half: `prepare`/`ask`/`record`; any failure leaves the classifier alone. |
| `judge/client.rs` | The judge's post and its occupant: one POST to TypeSafe per call, answers read by question name, every failure an error and never an answer. |
| `judge/correction.rs` | a completed worktree run whose gate failed, and its correction — one more turn in the same conversation and tree, with its own clock. Owns the lineage questions that decide whether a correction may happen. |
| `judge/redact.rs` | Redaction pipeline for text shown to the judge. |
| `judge/resolve.rs` |: how a block in an unattended worktree run is resolved — three events and four fixed outcomes, each event's default being today's behaviour. |
| `judge/resolve_review.rs` | the resolver's own review queue — one entry per unit — the labels a person's decisions give it, and the readiness its `enforce` is gated on. |
| `judge/review.rs` | The judge's review queue and the readiness that follows from it. |
| `knowledge.rs` | Parent of `knowledge/`. What the agent knows and what a run is told: one store read in four layers (semantic, episodic, procedural, working) and the pure `render` that turns admitted rows into the prompt. No row reaches a prompt until a person approves. Scope: `machine -> project -> job`. |
| `knowledge/cover.rs` | A general (`generalised`) lesson covers the undecided rows it was made from: `tidy_covered` archives them and expires their questions (never rejects), `uncover_in` (called by `revert`) gives them back with a fresh pending proposal. |
| `knowledge/decide.rs` | Knowledge decision paths and decision errors. |
| `knowledge/folder_sweep_tests.rs` | Test-only: the folder invariant for notes and lessons: a source sweep that every `INSERT` into `knowledge` or `owner_notes` sets `folder_id`, the landing places of the default folders, and that a folder move changes nothing an agent reads. |
| `knowledge/history.rs` | Knowledge history, evidence tagging, and findings. |
| `knowledge/observe.rs` | The write door of conversation observations (`observed`, scope `observation`, never in a prompt) and their 60-day age sweep. |
| `knowledge/propose.rs` | Knowledge proposal write paths and provenance. |
| `knowledge/rework.rs` | Rework ledger records (root cause, fix, lesson) become episodic trial lessons without a model, one per cause, reinforced when the cause recurs in another task. |
| `knowledge/select.rs` | Pure knowledge scoring, selection, and rendering. |
| `knowledge/signature.rs` | Failure signature generation and normalisation helpers. |
| `knowledge/store.rs` | Knowledge-store reads and closing working rows. |
| `knowledge/vocab.rs` | Silver vocabulary of knowledge rows: decision kinds, sources, statuses, approval values, `generator=spec`, the `docs.gold` setting and the settings with their defaults. |
| `lib.rs` | The library crate root: declares every module except the binary's (`main`, `cli`, `startup`), `nucleos-http`'s (`http`, `route_index`) and `nucleos-app`'s, all `pub`, so an `http.rs` edit recompiles only `nucleos-http` and the binary; `testkit` exposes fixtures to tests. |
| `loadout.rs` | The one resolver every spawn site with an agent goes through: builds the knowledge `Context` (machine -> project -> team -> agent -> job, node, files) and briefs it through `brief::of`. Phase 1b is memory only; tools and context refs arrive later. A read failure starts the run without a brief. |
| `machine_config.rs` | The location of this machine's legacy settings files (`root()`, `~/.nucleos/`, shown as `~/.nucleos/<file>`, never an absolute path; what the one-time importer reads) and the table of credentials (`SECRETS`, `secret_for`). Settings themselves are database rows: see `settings/`. |
| `machine_id.rs` | This install's stable machine id: a UUID generated at first start and kept in `schema_meta` (`machine.id` in `nucleos.db`). Unlike the pairing alias, which differs per paired machine, it is the same for every peer that asks, so a move history entry can name its destination unambiguously. |
| `main.rs` | The binary of the `nucleos-daemon` package (exe `nucleos-core`). Startup orchestration only: logging, storage, reconcile, secrets, `AppState`, HTTP router (built by `nucleos-http`), background tasks, serve. No business logic. |
| `map.rs` | The structure layer of a project's map: what modules exist and what they import. Pure (path in, data out, no SQL or HTTP); nothing is persisted, the derivation runs on every read. |
| `map/anchor.rs` | Which document a file's bare section-sign numbers name: the question put to a model about one file, the parse of its answer and two arithmetic facts. Pure apart from probing the filesystem for where documents live. |
| `map/flows.rs` | A project's key flows, declared in `.nucleos/flows.yaml` and verified by text, never inferred. Pure apart from reading the files it names through `inspect::resolved_within`. A flow that no longer matches the code comes back stale with the step that broke. |
| `map/intent.rs` | The intention layer of a project's map: what a spec decided, one line at a time. Pure: the prompt and the parse live here, rows are in `map/store.rs` and routes in `http.rs`. |
| `map/items.rs` | Parent of `map/items/`. What ONE file declares and which declarations use each other (a node is a function, not a module). Pure; reads Rust and TypeScript and counts what it could not see in `missed`. |
| `map/items/shape.rs` | Class-diagram extras for Rust: struct fields / enum variants (`Items.members`: `owner`, `name`, `kind` field or variant, `ty`, `exported`, `line`) and flattened `use` paths (`Items.uses`: `path`, `line`). TypeScript returns both empty. |
| `map/items/typescript.rs` | The TypeScript reader: a TS file's top-level declarations and class methods (`ts_items`). |
| `map/join.rs` | The junction between what a spec decided and what the code implements: reads section-sign references out of a source file and checks them against approved decisions, saying how firmly each is tied to code. The payload says which parts are approximate. |
| `map/layers.rs` | The layers of a project's modules, derived from the import graph, frozen once as a baseline and used to judge each later import that climbs a layer; a violation says whether it is `new` against the baseline. Pure; baseline rows are in `map/store.rs`, routes in `http/map.rs`. |
| `map/orphan.rs` | Whether a decision has no code, or lost the comment that said it had: the declared-without-code pile rests on the absence of a section-sign reference in a comment, with no static analysis or naming convention beneath it. |
| `map/ratchet_tests.rs` | Test-only ratchets over the sources: every entity status write sits beside the call that records it, and no entity gains a state its diagram does not draw. |
| `map/recency.rs` | The ordering of the map: what moved last arrives first. Recency, not importance, because importance would need a judgement only the owner may make. Also holds the anchor digest, whose form is a contract with the code that writes it. |
| `map/seam.rs` | Where the núcleo ends and the shell begins: the routes this daemon registers, the calls the shell makes, and which do not meet. Pure scan, not a parser; what it cannot read it counts rather than reporting a route as unwanted. |
| `map/stamp.rs` | What a stamp means and the three expiry rules. The verdict is the owner's alone. Keeps the rules and no SQL, mirroring `map/store.rs`, which keeps the rows and no rules. |
| `map/states.rs` | The state machines a project's code draws, read as text: every compare-and-set `UPDATE <table> SET <status column> = ... WHERE status = ...` is a transition, grouped per (table, column). A pure extractor over Rust, Go and `.sql`; a `*State` enum counts when its docs name arrivals and exits. |
| `map/states_live.rs` | The live layer of the state machines: per entity the instances in each state, the transitions of the last N hours (they thicken edges), the states the log never saw, and the path one instance walked, all read from `state_transitions`. |
| `map/store.rs` | Where the intention layer's rows live. Split from `map/intent.rs` by the mirror of that module's own reason: the prompt and the parse are the part worth testing without a database, and this is the part worth testing without a model. Keeps the map's SQL together, and far from `http.rs`. |
| `map/triage.rs` | What the triager is allowed to answer: the model's second pass over one node with its mechanical proof, answering whether it deserves the owner's look. Pure prompt and parse; knows no SQL, no HTTP and not which model answered. |
| `mcp_tools.rs` | Parent of `mcp_tools/`. The `rmcp` stdio MCP server (`--mcp-tools`) exposing daemon operations (runs, proposals, budget, kill switch, `vcs_request`/`vcs_ticket`) as tools the assistant CLI can call. `ToolEffect` classes each tool. Talks to the daemon only via `daemon_client.rs`. |
| `mcp_tools/backlog_view.rs` | The compact view of `spec_backlog`: counts per status plus the specs with a tree or an error, one line per spec, and the "never discovered" answer in place of an empty list. |
| `mcp_tools/boxes.rs` | Which tools each box serves, the admission rule, and the worktree, ticket and client a box's calls are held to. |
| `mcp_tools/brain_tools.rs` | The `brain_ls`, `brain_read` and `brain_search` tools: they only translate to `/brain/tree/*`; `brain_tree` decides what is seen. |
| `mcp_tools/compact.rs` | Compact-by-default answers: `Detail` (summary/full), `cap_value`/`compact_value` (bring a JSON value under ~8000 chars with a `truncated` note saying what was dropped and how to get more), and the `tree_status` and `get_run` summaries. and the `node_tree` summary. |
| `mcp_tools/context_tools.rs` | The `memory_append`, `decision_append` and `context_list` tools: thin over `POST /context/entries` (`central/context/api.rs`), worktree-fenced like `record`; every append field is one line and a correction is the `supersedes` field. |
| `mcp_tools/effects.rs` | What each tool does to the world: `ToolEffect`, the effects table and the effect of one call. |
| `mcp_tools/fence.rs` | What leaves the server: outgoing filtering, the untrusted-content fence and its nonce, and redaction of rendered text. |
| `mcp_tools/local_box.rs` | `LocalToolBox`, the in-process tool box, and its bounded reads of project files. |
| `mcp_tools/ops_tools.rs` | The `#[tool]`s that act on the browser, the owner's controls and the repository (`ops_tools` router): browser sessions, proposals, budget and kill switch, the VCS queue, GitHub and verification. `server.rs`'s `tool_router()` adds the three routers (`work_tools`, `ops_tools`, `task_tools`) together. |
| `mcp_tools/params.rs` | The parameter structs each tool deserialises its arguments into. |
| `mcp_tools/server.rs` | The MCP server itself: `McpBox`, `NucleosTools`, its `ServerHandler` and `run_stdio` with its arguments. |
| `mcp_tools/task_tools.rs` | The task-claim `#[tool]`s (`task_tools` router): `task_list`, `task_claim`, `task_release`, `task_done`, `task_report` and `task_decline` of one shared problem with one owner, over the `/tasks/*` routes of `http/tasks.rs`. |
| `mcp_tools/tools.rs` | The `#[tool]`s for work, knowledge and the team (`work_tools` router): projects, council, runs and jobs, email, the web, team notes, models and chats. |
| `memory_budget.rs` | Module docs and declarations of the memory budget: keeps a state dir's `memory.md`/`decisions.md` inside a declared token budget (default 2000), archiving removed entries to `memory-archive.md`, never deleting; documents the "earns its place" usage signal. |
| `memory_budget/plan.rs` | **Pure.** Splits a memory file losslessly into entries, scores them (`refs * 0.5^(days/30)`), and `compact` picks the lowest-scoring unpinned entries to leave until the text fits the budget. |
| `memory_budget/run.rs` | I/O and the daemon-tick entry point: `tick` (archive first, then atomic live write; refuses a git work tree), `restore` (all, one version or one entry) and `resolve_budget` (declared value or default). |
| `memory_budget/usage.rs` | `UsageTable`: per-entry reference count and last-used time, the usage signal, stored as `memory-usage.json` in the state dir. |
| `migrations.rs` | TODO: say what this file is responsible for. |
| `models.rs` | Parent of `models/`: which model answers — `agent_decide.rs`, `agent_report.rs`, `agent_route.rs`, `agent_spawns.rs`, `model_catalog.rs`, `openai_compatible.rs`, `local_agent.rs`, `route_advice.rs`, `route_report.rs`, `seat_advice.rs`. Only `pub mod` lines. |
| `models/agent_decide.rs` | The decision behind `POST /hooks/agent-model`: `decide` (off ⇒ nothing; explicit kept; `wf-*` skipped; router inside the Claude families, else the ladder; one rung up after a recent failure; shadow records, apply returns the alias; every internal error answers `failopen`). |
| `models/agent_report.rs` | `GET /agents/route-report`: cost per completed task (actual vs projected), re-dispatch rate and the shadow-to-apply gate (`evaluate`); `should_fall_back_to_shadow` and `guard_apply` only ever move agents from apply back to shadow. `skipped` rows are excluded. |
| `models/agent_route.rs` | The model ladder: `Rung`, `classify`, `escalate`, `rung_of_model_id`, `head_chars`, the spawn `Source` values, and the floor under `plan`/`review` steps (`at_least`, `stage_model`, `hold_route`). No IO. |
| `models/agent_spawns.rs` | Store of agent spawns (`agent_spawns`, migration 0305): `record_spawn`, `record_outcome` (SubagentStop), `recent_failures` (rungs that failed for a near-identical description), `sweep_lost`, `similar`. |
| `models/local_agent.rs` | The tool loop for a model running on this machine: the `ToolBox` trait, `run_turn` and the prompt-injection barrier (after untrusted text, `permitted_after_untrusted` refuses every acting tool, fail-closed). Owns no tools; their `ToolEffect` classification belongs to `mcp_tools.rs`. |
| `models/local_ctx.rs` | The one `num_ctx` every local Ollama generative call sends: resolved once at startup from `local_context_tokens` (default 8192), clamped to the probed model window, plus `fit_text` to cut an input to that budget. |
| `models/local_gate.rs` | The process-wide, priority-aware gate in front of every local-model (Ollama) call: interactive calls proceed at once, background calls run one at a time and are dropped when an interactive call registers. Priority comes from a task-local. |
| `models/model_catalog.rs` | Model discovery: display names, family/runner from an id, vendor `/v1/models` parsing, grouping newest-first, the versioned fallback catalogue, and the 1-day cache. Keys are handed in by main.rs; never reads the keyring. |
| `models/openai_compatible.rs` | `OpenAiCompatibleChat`, a second `local_agent::LocalChat` implementation beside `runner.rs`'s `OllamaChat`, for any endpoint speaking `/chat/completions` (OpenRouter or a local server). The key is passed in, and construction refuses when none was found. Knows nothing about model choice or routing. |
| `models/route_advice.rs` | The local llm-router as adviser on which model and effort run a launched agent: the daemon decides, the router suggests. Reads `~/.nucleos/router.yaml` (off by default), sends the daemon's rules in the request, keeps the fallback and `check_answer`. `resolve` runs inside `runs::spawn_run`'s task. |
| `models/route_advice/engines.rs` | The engines a node's pin may name and the runner that fronts the primary: `Engines`, `RoutedRunner`, the pin resolution and the construction of both (`front`). Re-exported from `route_advice`. |
| `models/route_advice/item_context.rs` | What a routed run knows about its item: `ItemContext` (files, attempt, last gate output, models that already failed it), `ItemRef`, `failed_label` and the best-effort `item_context` read. Re-exported from `route_advice`. |
| `models/route_advice/probes.rs` | Capability probes of the router: `shape_refusal` (can an engine take a run of this shape, from its adapter's declared capabilities), `registered_kinds`, `model_of`, `choice_runner`. `codex_refusal` stays in `route_advice`. |
| `models/route_doc.rs` | `RouterDoc`: the serialisable twin of `RouterConfig` (strings, not enums) that owns the router's validation; `parse_config` and the settings registry both go through it. |
| `models/route_report.rs` | `GET /route/report?days=N` (default 30, clamped 1..=365): a read-only account of router advice against what launched, with gate-judged eval rows and A/B arms, so the owner can judge shadow versus apply. Read-only key scope. |
| `models/seat_advice.rs` | The llm-router's advice for agents launched outside `runs::spawn_run`: a cloud team seat, a cloud council seat (effort only, never the model) and a director's recruit. Each surface has its own switch; `off` makes no call. The advice lands in the seat's `runs` row. Local seats never reach it. |
| `node_scope.rs` | The scope fence of a work node: the PreToolUse hook refuses a file edit by a run behind a `running` node when the file is in its worktree but covered by neither the node's `owned_paths` nor the shared list (`DEFAULT_SHARED_FILES` or `speed.yaml`). Fail-open; shell edits are not seen. |
| `onboarding.rs` | Whether a project was onboarded (marker `~/.nucleos/projects/<id>/onboarded.yaml`, required for activation) and the act that onboards it (`POST /projects/{id}/onboard`): check the gate command, detect harnesses, install the classifier hook, store `gate_command`, write the marker last. |
| `ops.rs` | The operations view's read API and its JSON contract (module doc): `GET /ops/live` (NDJSON), `GET /ops/snapshot` and `GET /ops/heavy` (`heavy.py status --json`, 3 s cache). In no `auth.rs` scope table. A module of `nucleos-app` (`app.rs`), merged into `protected` by `http.rs`. |
| `ops/heavy.rs` | `heavy.py status --json` run through `python` with a timeout, behind `HeavyCache` (3 s TTL, single-flight, failures cached too). Finds the script as the capacity probe does. |
| `ops/hub.rs` | `OpsHub`: the single task behind `GET /ops/live`, started by the first subscriber and stopped by the last. It publishes `state_transitions` rows by `seq`; a new client replays from `since` or gets a snapshot, and one that fell behind gets a fresh snapshot. |
| `ops/machine.rs` | TODO: say what this file is responsible for. |
| `ops/machine_answers.rs` | Who answered when a machine did: folds `decisions.origin` and `chat_asks.answered_by` into judge / auto_default / auto_resolve / selector, newest first; people are not listed. |
| `ops/postgate_strip.rs` | The post-merge commit strip (data for the postgate strip): per project last green, red since, running and tip shas, with `covered_sha` and `held_note` kept apart and bisection probes as green / red / inconclusive. |
| `ops/route.rs` | `GET /ops/live[?since=]` (NDJSON pumped through an in-memory pipe, 15 s heartbeat), `GET /ops/snapshot`, `GET /ops/heavy` (503 when `heavy.py` cannot answer). The hub and the cache hang off the router as an `Extension`. Admin-only for remote devices. |
| `ops/snapshot.rs` | The one-transaction aggregate for the journey diagram: count, oldest age and items per stage from runs, jobs, tree branches, vcs_requests, postgate_state and task_claims, with a one-word cause for stopped items. |
| `ops/waiting.rs` | What waits on a person, the five families each counted once, listed for `GET /waiting/*` and the `waiting` stage of `GET /ops/snapshot`. |
| `owner_notes.rs` | The owner's own notes (migration 0160): `owner_notes`, their links and event history, plus FTS; owner-only, so nothing here reaches an agent's prompt except `distill.rs` through `active_note_texts_for_project`. |
| `owner_notes/embeddings.rs` | Local-embedder vectors for owner notes (`owner_note_embeddings`), the backfill loop and its own nudge. |
| `owner_notes/related.rs` | Notes linked to a target, and related notes by embedding, shared target and text. |
| `owner_notes/review.rs` | Weekly review of the notes, sent once per ISO week to the owner's channel. |
| `ownership.rs` | Who is the legitimate author of a file in a project, as data: every row names what it is for and its home (relative to the project root), served by `GET /projects/{id}/ownership`. Decides who may author; performs no write. |
| `phase_prompt.rs` | The role and phase instruction block, identical for every engine: `role_instructions` condenses what each cockpit allows, bounds and emits, and `phase_prompt` puts it ahead of the task behind a marker, so a second application is a no-op. |
| `plan_guard_tests.rs` | Test only: query-plan regression tests with `sqlite_stat1` fixtures, so a hot query that stops using its index fails a test. |
| `power_throttle.rs` | Keeps the daemon and every process it spawns out of Windows execution-speed throttling (EcoQoS): self opt-out, plus a no-limit job whose completion port names each new process to opt out. No-op off Windows. |
| `presets.rs` | Saved run configurations (create/list/get/update/delete), owning the `run_presets` table and preserving the same launch fields as `runs::CreateRunRequest`; never starts a run itself. |
| `price_refresh.rs` | Keeps `prices_as_of`/`model_prices` of the `models` settings document fresh: fetches Anthropic's pricing page and OpenRouter's catalogue and writes through `settings::update`. Runs daily and on `POST /analytics/devtime/prices/refresh`. |
| `price_refresh/parse.rs` | The pure half of the refresh: two fetched bodies in, the typed prices and the warning lines out, both pinned by a test; no network, database or clock. |
| `project.rs` | Parent of `project/`: what NucleOS knows about one project — the commands it declares (`commands.rs`), the lists it keeps about itself (`policy.rs`), the readings its workspace leads with (`readings.rs`) and where its state lives on disk (`state.rs`). Declares its children and nothing else. |
| `project/commands.rs` | The shell commands a project declares about itself (`gate`, `fmt`, `typecheck`) and what each last said. **Not `commands.rs`**, which reads the slash commands a conversation can offer from `.claude/commands/`. |
| `project/policy.rs` | The lists a project keeps about itself: what its worktrees may run, what the GitHub manager may do on its remote, where a landing may be sent, and who may answer for an `auto` conversation. Permissions only; nothing here executes. **Not `project/commands.rs`.** |
| `project/readings.rs` | The four readings a project's workspace leads with, behind one route: all four aggregate a project's finished runs in the same window. The arithmetic is read out of the modules that already own those numbers. |
| `project/rules.rs` | Reads a project's `autopilot` and `workflow_pins` documents from the settings snapshot (`rules::autopilot`, `rules::pins`); nothing stored is the default and an unfitting document is `Err(DocumentUnreadable)`. Also the shared reader test support (`testing::Home`). **Not `project/state.rs`**. |
| `project/state.rs` | Where NucleOS keeps what it knows about ONE project: `~/.nucleos/projects/<project_id>/` (`dir`), holding the autopilot, workflows, onboarded and materialized records. Keyed by `project_id`, so every worktree shares it; `valid_id` refuses a foreign id. |
| `proposals.rs` | Action-approval proposals, their audit trail (`proposal_events`) and the single-use grants that authorize an approved resume's next tool call. Owns proposal state only; `hooks.rs` decides when to create one, `runs.rs` how a resume restarts. |
| `proposals/decide.rs` | Deciding a proposal as a service function: `approve`, `DecideError` (with `into_http`, the one status/body mapping) and `ApproveInput`; four kinds so far (contact-merge, refinement, calendar-event, github-action). |
| `proposals/wake_guard.rs` | Test-only sentinel: scans `src` and fails when a production `INSERT INTO proposals` sits in a function that is not a listed creator, or when a listed creator (or its caller) does not call `bump(` on the proposals topic. |
| `push/args.rs` | Argument parsing of `--push [<ref>]` and `--push-status`: the flag tests, the default ref (`master`) and the ref validator (no `..`, no leading `-`, a conservative character set). |
| `push/daemon.rs` | The daemon calls of a push: the fix run (create and poll to its end), the `/vcs/land` request from the push worktree and the single owner `decision_append`. Blocks on a captured tokio handle because the engine runs on a blocking thread. |
| `push/engine.rs` | The push pipeline as a state machine over `PushEnv`: freeze the ref to a SHA, verify, at most 3 self-fix rounds (then ONE owner notification and no push), fast-forward push, one re-freeze when origin moved, and return the fixes through the land queue. |
| `push/engine/tests.rs` | Engine tests over a fake `PushEnv` (queued verdicts, origins and push results): green, fixed, exhausted, dead fix run, inconclusive gate, origin moving once and twice, rejected push, red or conflicting combination. |
| `push/env.rs` | The `PushEnv` trait: every side effect of a push (git, gates, fix agent, push, land, owner notification, progress line) behind one interface, plus the `Verdict` and `PushResult` it speaks in. |
| `push/git.rs` | Git wrappers for the real environment: rev-parse, ancestry, the push worktree, the fast-forward-only `push origin <sha>:master` (never forced, with the push-permission env markers) and the stale-rejection test. |
| `push/mod.rs` | Parent of `push/`: documents the six-step pipeline of `nucleos-core --push` and declares its parts. |
| `push/real.rs` | The real `PushEnv`: git for refs and worktrees, `scripts/push_gates.py` for the verdict (exit code mapped to green, red or inconclusive), the daemon for fix runs, land and the owner decision. |
| `push/status.rs` | The `push_status` surface: one-line progress events and the final verdict of the last push under `<data dir>/push/`, read back by `--push-status`. |
| `push_cli.rs` | `nucleos-core --push [<ref>]` and `--push-status`: the entry point `cli::run_subcommand` calls. Loads the daemon token, runs the pipeline on a blocking thread, prints the verdict and exits 0 only when the ref reached origin/master. |
| `quota.rs` | How much of each assistant's usage limit the owner has burned: the `quota_readings` table, the fidelity ladder, `GET /quota`, the `quota_warning` feed line (`quota_warnings`) and the quota brake, which fails open on missing or stale state. Not `budget.rs` (dollars). |
| `quota/client.rs` | Typed HTTP client for the quota sidecar's loopback API, so `quota.rs` never learns the sidecar speaks HTTP. Carries no provider credential in either direction: the sidecar reads Claude Code's own token at the point of use and answers with a fraction. |
| `relaunch.rs` | Bringing the daemon back after a requested restart: the exit plan (code 21 under the supervisor, otherwise a detached relauncher), the swap of a staged `nucleos-core.next` over the running exe, and the relauncher that waits for the old pid. Effects are injected so tests spawn nothing. |
| `relay.rs` | Whether the conversation at the end of a chain may hand a message on to another: pure `admits(chain, to)` gives a verdict; `admit` runs the four brakes and writes the `chat_relays` row. Starts no turn; `assistant.rs` does the relay. |
| `release_cli.rs` | `nucleos-core --release-activate <project> <integration-branch> [--from <branch>]`: the owner's offline door to `execution/release_activation.rs`. Refuses (exit 3) while a daemon answers and never creates a missing database (exit 4). |
| `remote.rs` | Secure remote access, domain half: one-time pairing codes, device sessions, the armed/disarmed state and `RemoteConfig` (`~/.nucleos/remote.yaml`, off by default). Only hashes are stored. Decides who a paired browser is; never what it may reach (`auth.rs`). |
| `remote/passkeys.rs` | The passkeys of an owner's remote device (table `remote_passkeys`): `standing`, `add_passkey`, `replace_passkey` and `open_step_up`. Stores the gateway's opaque credential JSON and never logs it; the WebAuthn ceremony is the gateway's. |
| `remote/setup.rs` | Turning remote access on and off from the app: the closed list of Tailscale calls (never Funnel), the readers of `tailscale status` and `serve status`, finding the gateway page, and writing `remote.yaml`. |
| `remote/stepup.rs` | One-time, hash-only browser step-up tickets: creation bound to the calling device, ticket lookup, and atomic consume that grants only that device's normal five-minute window. Never a session or credential. |
| `repo_trigger.rs` | The slower (5-minute) poller: watches configured branches for a moved SHA and fires a run the same way the scheduler does, arming first-seen triggers without firing. Shares the scheduler's kill-switch/budget/WIP gates but runs on its own cadence — `git fetch` is too network-heavy for the 30s tick. |
| `resolver.rs` | The half of the conflict resolver that STARTS one: a 60s loop that finds an `escalated` merge nobody has attempted, stages it on the merge's target and hands it to an agent, capped per merge. `land_finished` hands a gated resolution to the queue; the agent never lands. |
| `resolver/continuation.rs` | Finds the earlier resolver run of the same request, so a conflict that reappears after master moved continues that session in its worktree instead of starting cold. `find` picks it; `MAX_CONTINUATIONS` (3) caps it and `note_continued` records each one in the feed. |
| `resolver/discards.rs` | `record_discards`, the resolver's pass that works out what ONE published resolution left behind and writes it to `vcs_requests.discarded` (an unknown marker when git cannot tell). Runs even with the kill switch engaged and feeds a feed row only when something was lost. |
| `resolver/excused_land.rs` | TODO: say what this file is responsible for. |
| `resolver/finished.rs` | The questions `land_finished` asks about ONE finished resolution: `finished_merge_head`, `request_is_moot`, `branch_already_queued`, `short_head` and `announce_once` (the failed-resolution notice, deduped across restarts). Each reads; only `announce_once` writes. |
| `resolver/gate_infra.rs` | Gate errors that name infrastructure (verification timeout, gate timeout, gate script differs) on a resolution run. `is_infra_gate` classifies the gate output; `InfraRetries::next` decides wait, land or refuse once the retries are spent. Spawns no agent. |
| `resolver/gate_retry.rs` | The resolver's one re-run of a gate that `failed` on a finished resolution. `Refusals` keeps the refused (request, head) pairs and one spawned retry per pair, marked in `backoff_store` so a restart does not re-run it; `project_gate` is the real runner and `refusal` words the announcement. |
| `resolver/governance.rs` | Conflicts in governance files: asks the owner's `approve-paths` approval on the conflict ticket, and makes the merge resolvable once every path is approved; owns `vcs_governed_asks`. |
| `resolver/inherited.rs` | Red gate steps a resolution inherits from its parents. `judged` wraps the retry's gate run: a failed verdict whose failing steps are a subset of the parents' failing steps passes; a step red on neither parent still refuses. Unmeasurable keeps the red. |
| `resolver/landing_lookup.rs` | Which escalated merge a branch answers, when a conflict resolver opened it: what landing reads to verify it, link it and choose its target. |
| `resolver/merge_scope.rs` | Narrows the resolution gate to what the merge changed: points `NUCLEOS_GATE_BASE` at the merge-base of the merge's two parents so `gate-diff.sh` verifies only the reached units. Anything not a two-parent merge, or a gate command without `gate-diff.sh`/`gates.sh`, keeps the full gate. |
| `resolver/moot.rs` | `settle_moot`, the resolver's pass that settles escalated or blocked merges and rebases that no longer want a person: a record arm needing no git, and a git arm for gone, merged or landed source/target. Any git error leaves the row alone. |
| `resolver/moot/batch.rs` | The bounded rotating batch of `settle_moot` per tick: `MootCursor` (id of the last row started, in the loop's memory, no migration), `rotate` (rows after the cursor first, wrapping), `BATCH_ROWS`/`BATCH_BUDGET`, and `RowTiming` (git, verdict, settle) for the per-row debug line. |
| `resolver/parent_red.rs` | Records which red gate steps a resolution excused because its merge parents were already red: wraps `inherited::judged` and logs the reason with the run id when the verdict flips to a pass. |
| `resolver/prefmt.rs` | Formats a resolution before its gate runs so a rustfmt-only red never fails it. `before_gate` calls `format_resolution`: `cargo fmt -p <crate>` per Rust crate through `scripts/heavy.py` and `gofmt -w .` per Go module, then commits any diff. Fails open. |
| `resolver/premark.rs` | Conflict markers caught before a resolution is gated. `refuse_marked` and `before_gate` fail an attempt whose tree still has `<<<<<<<` lines, with the `file:line` list as gate output. `lead_with_previous_failure` puts the last failure atop the next prompt. |
| `resolver/prompt.rs` | Builds the merge-conflict resolver's prompt (conflicted files, merge-base and tip shas, scope and "fmt and gate run after you" notes) and names the tools the resolver agent may use. |
| `resolver/refusal_store.rs` | The (request, head) pairs the resolver refused, kept in `backoff_store` (kind `resolver`, key `<request_id>/<head>`) so a restart does not forget them. |
| `resolver/skips.rs` | Rows the resolver loop sets aside for an hour (in memory) so a head refused without spending an attempt does not hide younger escalated merges: `refuse_row` skips and tells the owner once, `active` feeds `next_conflict_except`. `Busy` is per project; `NoRoomOnDisk` and `AccountLimit` end the pass. |
| `resources/caches.rs` | Relocation of tool caches into managed directories through the child environment (`RELOCATED_KEYS`, `relocation_env`, per-project opt-out). |
| `resources/config.rs` | `ResourceConfig`: spec defaults, environment overrides and the ledger, retention, relocation and telemetry flags, which `enabled` does not gate. |
| `resources/http.rs` | Request handling behind the `/resources` routes. |
| `resources/kinds.rs` | Shared vocabulary of the resource manager: `SiteKind` with its default retention and cap, `Retention`, `Owner`, `Creator`, `SiteState`, `SiteSpec`. |
| `resources/ledger.rs` | The write-site ledger in `nucleos.db`: `SiteRow`, `SiteFilter` and the queries over them. |
| `resources/mod.rs` | Parent of `resources/`: the resource manager's ledger, retention, reclaim, probes and telemetry (not part of `AppState`). |
| `resources/owners.rs` | Looks up whether a site's owner is still alive. |
| `resources/pool_config.rs` | The pool limits the daemon writes for `scripts/heavy.py` to enforce. |
| `resources/probe/cpu.rs` | Probe of the machine-wide CPU load. |
| `resources/probe/disk.rs` | Probe of free space per volume and of disk I/O. |
| `resources/probe/fake.rs` | `FakeProbe`, the scriptable `Probe` for tests. |
| `resources/probe/mem.rs` | Probe of free RAM and commit charge and limit. |
| `resources/probe/mod.rs` | The `Probe` trait, `Sample`, `SeriesId`, the series names, `ProbeClass` and `system_probes`; parent of `probe/`. |
| `resources/probe/net.rs` | Probe of aggregate network throughput. |
| `resources/probe/power.rs` | Probe of the battery. |
| `resources/prune.rs` | Prunes the contents of system sites: logs, backups, staged binaries and scratch. |
| `resources/reclaim.rs` | The reclaim loop by retention; parent of `reclaim/`. |
| `resources/reclaim/caps.rs` | The one cap table: `CapTable`, `cap_table`, `enforce_caps`, `CapAction`. |
| `resources/reclaim/delete.rs` | Removes a reclaimed site from disk. |
| `resources/reclaim/order.rs` | The order in which due sites are reclaimed. |
| `resources/reclaim/rules.rs` | The safety checks a site must pass before it may be reclaimed. |
| `resources/reconcile.rs` | Compares the managed roots on disk with the ledger. |
| `resources/retention.rs` | Decides when each site becomes due, from its policy and its owner's state. |
| `resources/sampler.rs` | The task that reads the probes at their class cadence and feeds the telemetry store. |
| `resources/samples_db.rs` | The separate `resources.db` that holds size samples; losing it loses no ledger state. |
| `resources/service.rs` | The daemon task that runs the resource manager's periodic passes. |
| `resources/sites.rs` | The one point through which persistent directories are created and registered (`ensure_dir`, `register_path`, the pending queue and its `flush`). |
| `resources/sizer.rs` | Measures how much each write site occupies. |
| `resources/telemetry.rs` | The telemetry store: the in-memory ring of samples and its downsampled, capped persistence. |
| `restart_cli.rs` | `nucleos-core --restart [--force] [--timeout-secs N]`: calls `POST /system/restart`, follows `GET /system/update-readiness` and exits 0 (restart under way), 4 (limit passed, `waiting_on` on stderr), 1 (no daemon) or 2 (usage). `requester_run` comes from `NUCLEOS_RUN_ID`. |
| `retention.rs` | Age-based retention in small batches through `storage::retry_write` for settled `vcs_requests`, devtime findings/feedback, `task_claim_events`, resolved `tree_transitions` and `verify_runs.output_tail`. The windows are constants. |
| `role_policy.rs` | The role policy table: `Role` (root, orchestrator, leaf, reviewer), `policy(role)` with the conductor fence, node fence, git queue and open-children flags, and `resolve`, which takes the role from the `work_nodes` row. A call with no usable `agent_id` gets the most restricted role. |
| `route_index/generated.rs` | The generated route table (`ROUTES`, the parts below joined in order at compile time) and `schema_of`; written by `scripts/route_index_gate.py --write`, never by hand. |
| `route_index/generated/a.rs` | Generated: the route entries whose path starts with `a`. |
| `route_index/generated/b.rs` | Generated: the route entries whose path starts with `b`. |
| `route_index/generated/c.rs` | Generated: the route entries whose path starts with `c`. |
| `route_index/generated/d_h.rs` | Generated: the route entries whose path starts with `d` to `h`. |
| `route_index/generated/j_o.rs` | Generated: the route entries whose path starts with `j` to `o`. |
| `route_index/generated/p.rs` | Generated: the route entries whose path starts with `p`. |
| `route_index/generated/q_s.rs` | Generated: the route entries whose path starts with `q` to `s`. |
| `route_index/generated/t_z.rs` | Generated: the route entries whose path starts with `t` to `z`. |
| `route_index/hot.rs` | The six operations the supervisor prompt names verbatim (`HotOp`, `hot_ops`, `render_prompt_block`). |
| `route_index/mod.rs` | Declared in `http_lib.rs` (`nucleos-http`; moved up from the lib 2026-11-02: only `http.rs` reads it). The route index: every HTTP route the daemon serves, searchable by `GET /routes/search`. Holds `RouteEntry` and `Body`, and re-exports the table, the hot operations and the search. |
| `route_index/search.rs` | PURE: search over the route table — lowercase token AND-match over method, path and purpose, path hits ranked above purpose hits. |
| `route_index/tests.rs` | Tests of the route index: the table, the hot pairs, the search and the `/routes/search` handler. |
| `sandbox.rs` | The OS sandbox's single door: `Profile` and `profile_for` (derived from the run's mode), `spawn`/`spawn_prepared` returning a `Contained`, the clean-env allow-list, the `sandbox: off` switch and `SandboxStatus`. With no backend it spawns as the runners do. |
| `sandbox/artifacts.rs` | The owner's side of the crossing for what a unit could have written: `read_in` / `write_in` / `copy_in` (grant = the worktree, never `.nucleos`), `tampered_scripts` (refuses a link) and the caps `ARTIFACT_CAP` / `TRANSCRIPT_CAP`. |
| `sandbox/assistant_routes.rs` | The route table of `Scope::Assistant` (`ASSISTANT_ROUTES`: what an orchestrator turn's own key reaches, never approve/land/kill switch/config) and `mint_assistant_token`, the `assistant:` form of a conversation's stored `chat:` secret. |
| `sandbox/bundle.rs` | Importing a unit's work by bundle: `git bundle create` inside the sandbox, copied out, then an owner-side `git fetch` with `transfer.fsckObjects=true` into `refs/nucleos/incoming/run-N`. Refuses a missing prerequisite, a foreign base, an absent LFS object and commits that break `CommitRules`. |
| `sandbox/cache.rs` | Per-tree target dir and caches (Phase 2d): `TreeCaches` names the folders `clean_env` maps to env vars, `prepare` creates them as a copy of the owner seed (symlinks skipped), `remove` deletes them at job end (only a root it marked) and leaves the tree. Not wired into live runs until Phase 3b. |
| `sandbox/chat_repo.rs` | One repo per assistant chat per project: `ChatRepos::ensure` makes it on demand and closes the least recently used beyond `sandbox.pool_size`; `expire_idle` closes idle repos. Transcripts live in the chat config dir. |
| `sandbox/corpus.rs` | Test only: the corpus (planted junctions, links and hard links must be refused, never followed) and the text guard `an_unmigrated_reader_is_a_test_failure`. |
| `sandbox/crossing.rs` | The crossing: `read_crossing` opens without following reparse points, refuses more than one hard link, checks the path is inside the grant and caps the size; `write_crossing` is a same-process safe write behind a `CrossingWriter` seam for the later contained writer. |
| `sandbox/empty_dir.rs` | The empty per-run folder (`empty_run_dir(kind, id)` under the OS temp dir) a run with no project of its own starts in, so a seat never inherits the daemon's checkout; `None` if it cannot be made. Used by council seats. |
| `sandbox/gate.rs` | The gate's way through the door: `run_gate` / `run_argv` take a `RunMode` (`RunGate` or `QueueGate`), build the `RunScope` and hand `nucleos-base`'s gate runner a launcher that starts through `spawn_prepared`. Creates no directories. |
| `sandbox/guard.rs` | Source guards (test only): no agent or gate spawn outside `sandbox.rs` except an explicit allow-list (now only git/gh transport and a kill-only sweep), and nothing outside the sandbox names the switch file. |
| `sandbox/probe.rs` | `--sandbox-probe` (phase 3a-probe, Windows): checks run as the probe account, each declaring its expected result, plus the daemon-side checks (owner git config, nothing under a grant). Pure parts with the OS behind `ProbeOs`. Arms nothing until Phase 3b. |
| `sandbox/real_run.rs` | End of a real-mode run (Phase 2d): `finish_real_run` imports the unit's commits at once to `nucleos/run-N` and checks the branch out in the owner's checkout only with the explicit switch. Not wired into live runs until Phase 3b. |
| `sandbox/repo.rs` | The per-unit repository: `create_unit_repo` does `git init`, points `alternates` at the owner's objects and checks out one commit detached, every git step through `sandbox::spawn`. `create_shadow_repo` adds the owner's uncommitted diff, applied inside the sandbox. |
| `sandbox/win/accounts.rs` | Windows only: stub for the sandbox pool accounts; the install branch fills it. |
| `sandbox/win/acl.rs` | Windows only: the sandbox's file ACEs. Pure specifications (read denial, toolchain RX, unit-SID write grant, group write denial) and apply/revoke of exactly one explicit entry on one listed path with `SetNamedSecurityInfoW`. |
| `sandbox/win/contain.rs` | Windows only, test-only: file containment tests run through a probe child as the sandbox account (writes outside the grant, profile canary, closed folder, sibling of a denied file, shim resolution). All ignored: they need an elevated session and the installed sandbox. |
| `sandbox/win/desktop.rs` | Windows only: a private desktop inside `winsta0` made with `CreateDesktopW`, RAII-closed, with its `winsta0\<unique>` name for `STARTUPINFO.lpDesktop` and `grant_access` for the sandbox account. |
| `sandbox/win/install.rs` | Windows only: stub for the install and uninstall steps; the install branch fills it. |
| `sandbox/win/job.rs` | Windows only: the job object wrapper, RAII-closed, kill-on-close with the UI restrictions. Assigning a process, listing the process ids in the job, emptiness and termination all go through it: kill and tree enumeration use the job and nothing else. Not wired until the dispatch part lands. |
| `sandbox/win/launch.rs` | Windows only: the launch. `CreateProcessWithLogonW` suspended on the private desktop, stdio over named pipes, assigned to the kill-on-close job before `ResumeThread`, never retried on a failed logon. Also `WinChild`, argv quoting and the environment block. |
| `sandbox/win/mod.rs` | Windows only: declares the `win` submodules (`accounts`, `acl`, `desktop`, `install`, `job`, `launch`, `registry`, `scan`, `wfp`, `winsta`, and test-only `contain`) and holds the inline `grants` module listing the file access entries install, rescan and project registration add. |
| `sandbox/win/registry.rs` | **Pure**, OS-independent: the registered install list. Entries are appended before each change, persisted as a JSON file under the data dir, and read in reverse for uninstall. |
| `sandbox/win/scan.rs` | Windows only: the no-elevation ACL scan (D8.3). Computes the sandbox group's effective access with `AuthzAccessCheck`, compares it with a recorded baseline into a `Keep`/`Disarm` verdict, and discovers model C's targets (secrets by name, objects the group can write). Writes no ACE and arms nothing. |
| `sandbox/win/wfp.rs` | Windows only: the persistent Windows Filtering Platform filters on the sandbox group's `ALE_USER_ID`. Filter construction is pure and testable; a thin `FwpmEngineOpen0` wrapper installs and removes them in a transaction. Outbound only to loopback on the daemon/proxy ports; listen only on loopback. |
| `sandbox/win/winsta.rs` | Windows only: the sandbox account's minimal allow ACE on the process window station, without which a child on the private desktop dies at `user32` init. `StationGrant` is the RAII holder, counted per SID; the last drop removes only what the grant added. |
| `sandbox_cli.rs` | The elevated owner commands of the Windows sandbox: `--install-sandbox [--pool-size N]`, `--uninstall-sandbox` and `--sandbox-gc`. Pure flag parsing (`invocation`) and gc planning (`plan_gc`); the two that edit the database refuse while a daemon answers (exit 3). |
| `seed.rs` | The autopilot's own bundle, written to the library so it can be read back like any other. It lives on disk rather than compiled into the binary, so the canvas shows the workflow through one path only. |
| `sessions.rs` | The conversations already had in the IDE, found on disk. The only module that knows `~/.claude/projects/` exists; nothing is ingested, it reads the head of a transcript. `find` matches names found on disk, never a path built from a client's id, and the caller takes the directory from the file. |
| `settings.rs` | Configuration kept in the database: the process-global `Settings` handle, `get`/`get_opt`, the free async wrappers over the store, and `SettingsError`. Offline recovery is `settings_cli.rs`; data-directory resolution is `data_dir.rs`. |
| `settings/checks.rs` | `VerifyConfig::check` and `Pins::check`: the validators lifted out of the YAML parsers so the document path and the file path run the same code. |
| `settings/commands.rs` | `command_fields` and `FIELDS`: the configuration fields that hold a command, which a remote device may not write. |
| `settings/decode.rs` | Strict decoding for writes, lenient decoding for stored rows, and the canonical text a write stores. |
| `settings/import.rs` | The one-time YAML to database import, run once per start on the PRIMARY instance after `settings::init`. Each file with no document yet goes through its old `parse_*` function, is stored as version 1 and renamed `<file>.imported`. An existing document is never overwritten. |
| `settings/registry.rs` | The `Document` trait and the table of the 13 document kinds with their validators. |
| `settings/schema.rs` | The JSON Schema of every settings document, with the `x-widget` annotations the settings page renders from: the tests that pin `DocType::schema()` to the snapshots under `settings/snapshots/`. |
| `settings/scope.rs` | `Kind` and `Scope` (`machine` / `project:<id>`) with Display and FromStr. |
| `settings/snapshot.rs` | The in-memory view of the settings table (`Snapshot`, `Entry`, `Unreadable`) and the `Settings` handle that swaps it atomically. |
| `settings/store.rs` | The transactional store behind the handle: load, put, update, rollback, delete and history, one transaction per write. |
| `settings_cli.rs` | `nucleos-core --settings-reset <scope>/<name>` and `--settings-rollback <scope>/<name> <version>`: the offline recovery door for a settings document. Refuses (exit 3) while a daemon answers and never creates a missing database (exit 4). |
| `shutdown.rs` | Draining the daemon before an update replaces it: an in-memory `draining` flag, the live-run count the updater waits on, the wait that stops only after two quiet reads, and the middleware that answers 503 to routes that start a run. |
| `sidecar.rs` | Generic sidecar supervisor (spawn/wait/restart), reusable for any Go sidecar. Owns the process-global registry of what it last saw of each child, which `GET /sidecars` lists and `health.rs` grades from. Reports the OS `ErrorKind`, never a `FailureCategory`. |
| `source_scan.rs` | Where the core's Rust sources live, for the tests that scan them: `source_roots()` (`core/src` plus each `core/crates/*/src`), `rust_files()` / `top_level_rust_files()` and `is_top_level`. Compiled only for tests and the `testkit` feature. |
| `spec_backlog/accept.rs` | The one path an owner's answer takes (`answer_one`, shared with `POST /decisions/{id}`) and `POST /decisions/accept-proposals`, which answers every open decision of one subject or id list with its proposed answer. |
| `spec_backlog/answer_check/decide.rs` | The safety gate: `verify_quote` (whitespace-normalised substring, >= 20 useful chars), `section_hash`, and `decide`, which closes only on `ANSWERED` + high + verified quote; `SUPERSEDED` only proposes. |
| `spec_backlog/answer_check/eval_tests.rs` | Test-only precision eval over the hand-labelled resource-manager questions with stubbed classifiers and a lexical baseline. |
| `spec_backlog/answer_check/mod.rs` | Answer check (rules 2 and 4): `check_question` classifies one spec question with a `Classifier` and returns a `Checked` (`Decision` Close/Propose/Leave); every failure leaves the question open. |
| `spec_backlog/answer_check/request.rs` | The haiku classifier request (one question, strict JSON schema) and `parse_reply`, where anything out of schema is `UNSURE`. |
| `spec_backlog/answer_check/sections.rs` | Splits a spec by `##`/`###`, scores sections by lexical overlap with the question and keeps the top 3 under a 6000-char cap; no overlap means no model call. |
| `spec_backlog/answer_check/settings.rs` | Shadow/live mode, per-spec cap (60) and daily call cap (`CallBudget`) of the answer check. |
| `spec_backlog/answered_in_spec.rs` | Wires the answer check into the backlog: rule 2 (classify the open questions of a spec the scan marked changed; shadow/live), rule 4 (check a question before it is published), and the phase switches in `answer_check_settings`. |
| `spec_backlog/answered_in_spec_host.rs` | The daemon's `AnswerHost`: the no-tools model call, the spec file read and the shared daily call budget. |
| `spec_backlog/answered_in_spec_tests.rs` | Tests of the answer-check wiring: rule 2 phases, caps, reopen hash gate, idempotence, and rule 4 outcomes. |
| `spec_backlog/audit.rs` | Independent review and verification of extracted specs. |
| `spec_backlog/audit/evidence.rs` | The audit by evidence: the gate proves named test criteria, uncited or refuted ones go back to the tree for a bounded number of rounds, the rest reach the reviewer. |
| `spec_backlog/audit/evidence_tests.rs` | Tests of the evidence audit: gate proof, evidence rounds, citations that must exist, the legacy path. |
| `spec_backlog/audit_memo.rs` | Runs an audit once per: the persisted audit record of that pair is returned without verify or reviewer; a held audit is never recorded. |
| `spec_backlog/audit_outcome.rs` | What an audit report says about a finish's next step: whether verify measured nothing, the owner reason of an inconclusive audit, and whether doubt alone keeps a spec from done. |
| `spec_backlog/auto_resume.rs` | Queues single-spec finishes for audited specs stranded by a restart and for blocked specs whose dependencies are done. |
| `spec_backlog/backoff.rs` | The sweep's per-project backoff after a failed finish pass, on `backoff_store` (kind `spec_backlog`, key project id): 60 s doubling to 1 h, so a restart keeps it. |
| `spec_backlog/cancel.rs` | Cancelling a finish and lifting the cancel on a new request; re-exported by `finish`. |
| `spec_backlog/criteria.rs` | Validation of what the extraction agent returns: a spec's kind, criteria, dependencies and open questions. |
| `spec_backlog/daemon.rs` | The finish plan's daemon-side wiring: the launcher, preparer, verify and reviewer adapters, and how a project's root is resolved. |
| `spec_backlog/dep_path.rs` | A dependency spelled with another path prefix: the basename match `criteria.rs` uses, and the triage rule `dep_path_form` that closes such unknown-dependency questions and records the edge. |
| `spec_backlog/deps.rs` | Pure dependency planning for specs: a topological order, cycles reported as owner questions, and parallel groups. |
| `spec_backlog/estado.rs` | A spec's `Estado:` line, generated from the database (owner decision (a), migration 0304): the line left out of `content_sha`, its pure rewrite, the landing recorded on a landed tree's specs and the line written from that record. |
| `spec_backlog/extract.rs` | Criteria extraction over registered, immutable spec files. |
| `spec_backlog/finish.rs` | Finishing the backlog: one tree per spec, in dependency order, audited as each tree closes. |
| `spec_backlog/finish_claim.rs` | The per-project claim (`claim_project`, `FinishClaim`) that keeps two finishes from deciding for one project at once; re-exported by `finish`. |
| `spec_backlog/finish_feed.rs` | The feed lines a finish writes: one per spec that ended, and the line for a finish that could not run; `announce_failure` is re-exported by `finish`. |
| `spec_backlog/gate.rs` | Overlapping finish passes (#587): the project claim given back while a pass waits, the per-spec drive lock, the queue of single-spec requests (`spec_finish_spec_intents`) and the bound on transient tree-resume failures. |
| `spec_backlog/gate_tests.rs` | Tests of overlapping finish passes, queued single-spec requests and resume retries. |
| `spec_backlog/http.rs` | HTTP routes for the spec backlog. |
| `spec_backlog/mod.rs` | Spec backlog (migration 0264): a registry of spec files, their criteria, dependencies and owner questions. Module root; declares the submodules. |
| `spec_backlog/model.rs` | The spec backlog's closed vocabularies, the stable spec id and the registry's row types. |
| `spec_backlog/open_tree.rs` | `adopt`: one open tree per spec. Before `finish` launches a tree, an unfinished tree job on the spec's feature branch is recorded as the spec's tree and waited on instead. |
| `spec_backlog/orphan_decision.rs` | The triage rule `orphan_decision`: closes an open tree `d-*` decision no branch is parked on any more (branch dropped, merged or parked on another decision, or the tree finished/abandoned); any doubt leaves it open. Run by `triage_rules::run_rules`. |
| `spec_backlog/prompts.rs` | The extraction prompts: how a large spec is cut into sections and what the agent is told to return. |
| `spec_backlog/rekey.rs` | Temporary `.ai/specs` compatibility: moves a legacy spec row, its children and claims to the `<state_dir>` id, and records an incident instead of merging. |
| `spec_backlog/rekey_tests.rs` | Tests of the re-key of legacy backlog items: move, collisions with and without children, idempotency and claims. |
| `spec_backlog/review.rs` | The independent reviewer of a spec's criteria: the files or cited ranges it is shown under size caps, its prompts, and reading its JSON answer back. |
| `spec_backlog/scan.rs` | Discovery of spec files, which are read-only inputs to the backlog. |
| `spec_backlog/scope_ticket.rs` | The stored scope ticket of an audit waiting on verify (`spec_scope_tickets`): what it was submitted for, reuse of a matching one, and settling a poll of it. |
| `spec_backlog/stale_park_landed.rs` | The triage rule `stale_park_landed`: closes (`tree_work_landed`) the open `stale-park-*` decision of a tree whose feature branch is already an ancestor of the integration branch; any doubt leaves it open. Run by `triage_rules::run_rules`. |
| `spec_backlog/store.rs` | The spec backlog's storage: reads and writes over the registry tables and the owner's decisions. |
| `spec_backlog/stuck_audit.rs` | `reaudit_if_stuck`: before `finish` waits on an adopted tree that is stuck, audits its spec again (no `last_audited_sha` shortcut); a clean `Done` supersedes the tree and says so in the feed (`spec_tree_superseded`), anything else leaves the wait as it was. |
| `spec_backlog/test_proof.rs` | Deterministic proof of a criterion that names a test: the test exists unignored in the worktree and the gate the caller measured is green; no reviewer run. |
| `spec_backlog/triage.rs` | Batched per-spec triage of new questions held in the hidden `triage` status: one no-tools call per spec; an answer needs a citation and goes through `store::answer_question`, else `open` with a proposed answer; duplicates close with a reason. |
| `spec_backlog/triage_job.rs` | Daemon worker for `triage`: `DaemonTriageHost` and `run_triage_loop` (60 s tick, backlog enqueue every 10 min, wakes a finish sweep when an auto-answer reopens its file's backlog entry). |
| `spec_backlog/triage_rules.rs` | Decision triage rules: closes `sq-` rows of done/abandoned specs, normalized duplicates and extra stale parks per tree (revertible through `reopen`); `run_rules` is idempotent and also runs from the sweep. |
| `spec_backlog/triage_rules_inherited.rs` | Spec-question rules `rule:extractor_error` (not_a_question) and `rule:inherited_point`; skips reopened rows; plus `dry_run`/`render_dry_run`. |
| `spec_backlog/verdict.rs` | The pure "finished" rule: a spec is done only with a green verify and an independent reviewer's confirmation. |
| `speed.rs` | The speed profile's daemon half only: the NAME (`Speed`: `normal`, `fast`, `thorough`) and the CAPACITY it buys -- `team_multiplier` and `team_width`, the rule that widens a department round under `fast`. `Capacity::env` hands each session its speed and parallel ceiling. |
| `startup.rs` | Binary-only, beside `main.rs`: the daemon's one-off start work — seeding the workflow library, the file-to-database migrations, `reconcile_after_restart`, the pure role decisions, the local triage model probe and `local_assistant`. |
| `state.rs` | `AppState` — the ONLY place cross-cutting deps join (token, pool, runner, in-flight run handles, run timeout, workflow library root). `workflow_library: Option<PathBuf>` is resolved once at startup and is not an environment variable; `None` means no library. |
| `supervisor.rs` | Binary-only, beside `main.rs`: the `--supervise` loop the Windows logon task runs. Spawns the daemon in a kill-on-close job, sets `NUCLEOS_SUPERVISED=1` and on exit 21 applies the staged-exe swap before the next launch. Effects only. |
| `task_claims.rs` | Parent of `task_claims/`: project-level task claims. A problem the daemon detects or an agent declares is a task with ONE owner per project. Holds the enums (`TaskKind`, `Status`, `HolderKind`), `Holder`, the contract types and the lease constants. |
| `task_claims/approve_merges_route.rs` | `POST /projects/{id}/tasks/{task}/approve-merges` (#691): the owner's route that writes `task_approved_merges`; run and read-only scopes are refused by `auth` and again by the handler. |
| `task_claims/approved_merges.rs` | The `task_approved_merges` table: sibling tree branches the owner approved per ticket for a leaf to merge, written only by the owner's `approve-merges` route and read by the leaf-merge admission. Agent-written ticket text never counts. |
| `task_claims/approved_paths.rs` | The `task_approved_paths` table (#483): the files the owner approved per ticket, written only by the owner's `approve-paths` route and read by the PreToolUse gate. Agent-written ticket paths never count. |
| `task_claims/assignment.rs` | Binding assignment of a ticket: `check` runs before the claim's CAS and refuses a claimer on a live tree reservation, on a live offer to another holder, or on a machine key with no offer to the claimer (`master-red` and `fmt` exempt). A refusal is a `Lost` outcome. |
| `task_claims/autoclose.rs` | Closes machine tickets whose cause the resolver has settled: `close_settled_conflicts_at` closes a `conflict:` ticket once no unsettled escalated merge of the pair is left. Also the stale-ticket TTL (`stale_ids`, `close_stale_at`); live holders are spared. |
| `task_claims/branch_gc.rs` | Deletes the daemon's leftover `tree/*`, `fix/ticket-*` and `nucleos/run-<n>` branches. `gc_all` runs `gc_project` per project: a branch goes only if no live tree job, run or worktree holds it and its work is proven in the promoted branch, never for age. A project's first pass only logs a dry run. |
| `task_claims/competence.rs` | Who is competent to fix a ticket: `candidates` loads the live holders touching its paths; a `migration:` ticket has only the branch owner. `rank` (pure) orders by source then recency, dropping declined holders; `context` is what `claim_task`/`list_tasks` attach. |
| `task_claims/dedup.rs` | Keeps agent-declared tickets from duplicating: attach a new report or claim to a live ticket with the same title fingerprint or overlapping paths, and refuse a ticket whose paths all lie inside what a spec tree already plans. |
| `task_claims/direct_write.rs` | The daemon's half of "master is closed": `scan_all` (run by the resolver tick, fail-open) runs `scan_project` per project, finding commits on the target not produced by a succeeded request. A direct commit opens a ticket and one feed line; the owner closes it. Never auto-launched. |
| `task_claims/keys.rs` | Canonical task keys (`master-red`, `test:`, `file:`, `spec-item:`, `topic:` and daemon-only machine keys): lowercase prefix, `\` to `/`, project-relative paths, slug in `[a-z0-9-]`; unknown prefixes refused; `TaskKey::is_machine` marks daemon kinds. Pure string work. |
| `task_claims/launch.rs` | Automatic launch of an unowned ticket, capped at 2 per key in 7 days, then parking. `run_launch_loop` runs `tick`: reopens lapsed claims, then the pure `due` decides per open ticket (never `master-red` or `migration:` keys); a launch starts a tree on `fix/ticket-<id>`. |
| `task_claims/launch/delivery.rs` | Delivery of a `conflict:` ticket whose target is not the integration branch: `prepare_launch` cuts `fix/ticket-N` from the target, `deliver` queues the merge when the tree finishes, and `sweep` closes the ticket or notes a failed delivery once. |
| `task_claims/list_compact.rs` | The compact `task_list` (the dispatch ticket design): incidents only, one `#id key status holder|offered age` line each (≤160 chars), max 50 + "N more"; `id`/`detail`/`include`/`limit` give the rest, `detail` cut to 2000 chars. Served by `POST /tasks/list`; the shell keeps `http::tasks::list_tasks`. |
| `task_claims/machine.rs` | Daemon-side openers and closers of machine tickets: `open_machine_ticket` and `close_machine_ticket`. Also the `conflict:` openers/closers (`open_conflict_tickets`, `close_conflict`) and the `fmt:` ones (`fmt_unit_key`, `open_fmt_ticket`, `close_fmt_tickets`). |
| `task_claims/offer_sweep.rs` | The offer sweep `launch::tick` runs before any launch: an expired offer on an open ticket becomes an `offer_expired` event and the ticket is routed again; a non-launchable key with nobody to offer to, or expired past `LAUNCH_AFTER_SECONDS`, is parked via `launch::park_with`. |
| `task_claims/offers.rs` | Offering an `open` ticket to its most competent holder: `route` ranks candidates minus `declined_set` and sets `offered_to`/`offered_at` with an `offered` event. `decline` records `declined` or `ceded`. The offer binds while live (`assignment::check`): only the offeree's claim wins. |
| `task_claims/probes.rs` | The master-red probes: `begin_probe` / `finish_probe` (the single proof of a suspect group on master's HEAD, one `probing` row per project) and `begin_reprobe` / `finish_reprobe` (the single flight re-proving an open incident's red tests). Re-exported by `store`. |
| `task_claims/report_gate.rs` | The report gate of a machine ticket, called only from `machine::open_machine_ticket` (the `Reporter::Daemon` path): a daemon report is held when the ticket is parked, its `report_count` reached 100, `detail.sig` is unchanged, or the last report is under 10 min old. |
| `task_claims/reports.rs` | Reporting a problem without claiming it: `report` (one `BEGIN IMMEDIATE` transaction; the same key adds a row to `task_claim_reports` on the same ticket) and the pruning of reports beyond 50 per ticket. `store` re-exports `report`, so callers reach it as `store::report`. |
| `task_claims/resolve_route.rs` | Owner-only HTTP route that closes a ticket by hand, with a required note. |
| `task_claims/sessions.rs` | Interactive sessions for the claims: `touch_session` registers a session and renews its claim leases, `session_seen_in` validates a session id, `take_notices` tells a session once that its claim was taken or incident closed; `render_notice` is the one renderer. |
| `task_claims/startup_cleanup.rs` | The one-off startup cleanup of the tickets-despacho migration: `close_legacy_at` closes live `conflict:` tickets with no unsettled escalated merge and expired `direct-write:` tickets, leaving a live holder's. Idempotent, best-effort. |
| `task_claims/store.rs` | The claims SQL: `is_live`, the compare-and-swap claim in `BEGIN IMMEDIATE`, `create_or_adopt_open`, release/done with the previous holder kept in the event log, `report` (one ticket per key), `list_live`, `reopen_lapsed` and the startup reconciliation. |
| `task_claims/ticket_budget.rs` | Budget of automatic ticket trees for `launch.rs`: at most `tickets.auto_trees_max` (default 1, `speed.yaml`) alive; past it a due ticket stays `open`, no attempt counted; same `topic:` or hint paths merge into the oldest live one; `INFRA_RED_EVIDENCE`-only tickets are never opened. |
| `task_claims/ticket_context.rs` | The context block of one ticket: `render`/`block` give id, key, title, status, the last 3 reports, guard/hint paths and a `done when:` line from the pure `done_hint(key)` table. `offers::route` appends it to a run's offer note. |
| `task_claims/tree_binding.rs` | The trees a ticket is bound to (`task_claim_trees`): a claim, or the report that creates the ticket, records the tree, so an owner approval outlives the holder; the holder's own release removes it. |
| `task_claims/vanished.rs` | The subject-vanished sweep: `subject_vanished` gives the reason when a ticket's subject is gone (deleted path, gone or merged source, non-colliding number), fail-open. `close_if_vanished` closes unless a live holder works it; `close_vanished_at` sweeps live tickets. |
| `task_metrics/ingest.rs` | Idempotent ingestion from what the daemon already records: `ingest_trees` (jobs as requests, landed specs as integration, run telemetry as tokens/cost, `MemorySnapshot::in_budget`), `record_intervention`, `ingest_prompt`, `ingest_devtime_corrections`. |
| `task_metrics/mod.rs` | Parent of `task_metrics/`: the per-project task table (request to integration timestamps, size class, tokens, cost, memory-in-budget flag) and the owner's interventions by kind, feeding the metrics that judge a workflow change. Pure and generic. |
| `task_metrics/model.rs` | Closed vocabularies: `SizeClass` (comparability bucket), `InterventionKind` (status ping, approval, correction, unblock), `InterventionVocab` and the pure `classify_prompt`. |
| `task_metrics/reads.rs` | Read queries: `window_metrics` aggregates tasks integrated in `[from, to)` per size-class bucket (`BucketMetrics`, `WindowMetrics`): time per task, tokens/cost per task, memory-in-budget, interventions per task. |
| `team.rs` | Parent of `team/`: a director agent plans, specialists answer, a folder is the delivery. Decides the SHAPE of the work (roster, rounds, replanning, folder index), not its execution. Resume state is in the DATABASE; `team_tick` moves each live run as far as it can. |
| `team/actions.rs` | Actions a member proposes: validation, the proposal, and executing or refusing the due ones. |
| `team/api.rs` | The `/teams` HTTP handlers and their request and response shapes, plus the `/team-triggers` handlers (`list_triggers` and kin) so `trigger.rs` stays domain-only. |
| `team/config.rs` | Defining a department: validation, its slug, create/update/delete, its roster and the actions it is granted (`GRANTABLE_ACTIONS`, `TeamGrant`). |
| `team/ingest.rs` | Folding a landed answer back in: items, the workspace files, the director's replan, and finishing a run. |
| `team/launch.rs` | Launching a node: the director and specialist runs, their loadout, token and MCP config (`spawn_agent`), and failing a run that cannot start. |
| `team/lifecycle.rs` | Starting a run (`start`, `start_with`), cancelling it, reconciling orphaned runs at startup, workspace GC, and the two daemon loops. |
| `team/messages.rs` | What members say: reports to the owner (`report`) and notes to a colleague (`send_note`). |
| `team/plan.rs` | **Pure.** Reading the director's plan (`parse_team_plan`) and deciding what a run does next (`next_after_director`). |
| `team/prompts.rs` | The director, delivery and specialist prompts, and the folder index and roster lines they carry. |
| `team/recruit.rs` | Recruiting: suggesting a model, proposing a teammate, and approving the hire. |
| `team/rounds.rs` | The tick: `team_tick` moves each live run one step, enforcing the spend and round ceilings, the round width and the run capacity. |
| `team/trigger.rs` | What starts a department when nobody is asking. Separate from `scheduler_tick` because a department works over a FOLDER, not a repository; reuses only `next_fire` and `rule_timezone`. The spend ceiling is per-tree and a chain is braked statically and dynamically. |
| `telemetry_writer.rs` | Batched writer for shadow decisions/outcomes and `context_fill`: telemetry is queued and flushed in batches so it never holds the write connection per row. |
| `test_wiring.rs` | Binary-only, beside `main.rs`, compiled under `cfg(test)` only: declares the file-reading guards under `core/tests/` so they run inside the daemon's unit-test binary. Holds no code of its own. |
| `tests_map_merge.rs` | Pure three-way classifier for `nucleos.tests.yaml` merges: auto-merges additions only, otherwise names the owner-bound reasons; also the audit and owner-diff text helpers. |
| `tests_map_merge/tests.rs` | Unit tests of the tests-map classifier over the fixture cases. |
| `themes.rs` | Themes above the entities: `themes` and `theme_members`, groups of owner notes and knowledge rows close in embedding space. It PROPOSES only: a weekly pass clusters vectors and the owner accepts, refuses, renames or merges. Never writes knowledge, the feed or the outbox. |
| `token_efficiency.rs` | Watches per-run spend and reports when it stops making sense (uncached large prompt, run past the handoff ceiling, turns spent reaching a failure, total far above median). Observation only; never pauses a run. |
| `tool_loadout.rs` | The tools an agent or team holds beyond its box's base set: `loadout_tools` rows and events, a run's `request`, the owner's `approve`/`reject`/`revoke`, and the fail-closed `run_lists_tool` read. Does not decide which tools a box serves. |
| `transition.rs` | The append-only log of state changes (`state_transitions`): `record` writes a row on the caller's executor and bumps `Topic::Transitions`; `list_since` reads what followed a `seq`. Owns the table's SQL. |
| `transition/allowlist.rs` | Shrink-only baseline of the status writes that record no transition yet, as a count per file; read only by the ratchet. |
| `transition/postgate_log.rs` | What the post-merge gate logs about its moves: its colour changes (`postgate_transitions`) with their reader, and its red-handling phase changes in the transition log. |
| `transition/ratchet_tests.rs` | Test-only, declared from `map/states.rs`: fails when an `UPDATE … SET status` in `core/src` has no recording call beside it beyond the baseline. |
| `transition/skeleton.rs` | The `status` values each diagram skeleton knows (`runs`, `vcs_requests`); the states extractor reports a table holding another as `outdated`. |
| `tree_cost/budget.rs` | Stub, not implemented yet: tree budgets. |
| `tree_cost/http.rs` | Stub, not implemented yet: the tree cost HTTP routes. |
| `tree_cost/leaf.rs` | What each leaf of a tree cost: its attempts (runs) and their cost and tokens, summed and by model. |
| `tree_cost/ledger.rs` | Stub, not implemented yet: the tree cost ledger. |
| `tree_cost/measure.rs` | Stub, not implemented yet: cache measurement. |
| `tree_cost/mod.rs` | Tree cost (migration 0265): per-tree spending, budgets, cache measurement and the wait policy. Module root; declares the submodules and holds the migration's tests. |
| `tree_cost/report.rs` | Stub, not implemented yet: the cache report. |
| `tree_cost/wait_policy.rs` | Stub, not implemented yet: the wait policy decision. |
| `tree_job/account_limit.rs` | Judges a node run that died on its account's limit (usage limit or 429): marks the account exhausted and re-picks; relaunch now when another account has room, else wait until the earliest reset plus a margin, with one feed row. |
| `tree_job/advance_queue.rs` | Advances one tree job on the event it waits for (a run end, a gate verdict, a settled merge or land): the bounded event channel, the consumer that dedups ids and runs `driver::advance_job`, the per-job lock a whole driver pass holds, and the slow-pass warning. |
| `tree_job/advance_queue_tests.rs` | Tests that a job advances on those events without a sweep tick, that an event during a pass causes one more, and that two passes over one job do not overlap. |
| `tree_job/after.rs` | A tree job that waits for another tree to land (`after` in `POST /trees`): the mark in `manifest.extra`, the pure evaluation of a predecessor, the launch rules and `release`, called by the driver before `root_pending::retry`. |
| `tree_job/agnostic_tree_tests.rs` | `#[cfg(test)]`: the engine matrix for trees (Codex only, Claude only, mixed): completion on each config, the context wrap limit, Codex readiness pins, cost totals, and a scan that no engine launches another. |
| `tree_job/already_landed.rs` | Finishes an integration tree as landed when its work reached the integration branch another way (a manual merge, a land outside the tree's own queue request): all branches settled with one merged and the feature branch an ancestor of the integration branch; records the tip as `land_sha`. |
| `tree_job/auto_default.rs` | A default answer for an owner question: `attach` / `park_or_ask_with_default` give an open decision an admitted action and a deadline, and `sweep` (from `wrap::tick`) answers an expired one with origin `auto_default`. Capped per node and job; only the relaunch is applied. |
| `tree_job/auto_resolve.rs` | A tree answering its own decisions (`autonomy.tree_decides_itself`): the `Config` of its caps, the PURE `is_owner_only` and `verdict`, and `resolve_decision`, which answers an open decision through `relaunch::answer_and_relaunch` with origin `driver`/`auto` and writes one feed line. |
| `tree_job/autofmt.rs` | The daemon formats a branch itself instead of asking a leaf: for a rustfmt/gofmt-only red gate, a done leaf's owned Rust paths, or a leaf blocked only on the formatter. Capped at 3 runs per branch, then `fix_suffix` asks the leaf. |
| `tree_job/autofmt_driver_tests.rs` | Test-only: the daemon-side formatter (`autofmt.rs`) through the real driver tick over a real repository and worktree (spawns a real `cargo fmt`): fmt-only red, the autofmt cap, a mixed red, a leaf blocked on `cargo fmt` and one blocked for another reason. |
| `tree_job/autonomy_rules.rs` | The autonomy block every daemon node prompt carries (decide inside your goal, `blocked` only for four reasons, `waits-for: <branch>` marker, defaults for red-on-master tests, MODULE_MAP rows and running out of context) plus the `Spec:` pointer line and `spec_path_from_goal`; pure text. |
| `tree_job/boot_counter.rs` | The durable per-node count of boot relaunches (`boot_relaunches`, migration 0333): `gate` counts each relaunch `relaunch_resumed` makes, refuses the 4th (`CAP` 3) and asks the owner once; reset by progress (context peak grows) or a real owner answer (`decisions::last_owner_answer_seq`). |
| `tree_job/branch_dropped.rs` | The triage rule `branch_dropped`: closes the open `d-*` and `stale-park-*` decisions whose branches are dropped from their job (terminal jobs too), run by `spec_backlog::triage_rules::run_rules`. |
| `tree_job/branch_size.rs` | Measures the disk a branch's target directory takes (`dir_size_bytes`): a linked root is resolved first, links met inside the walk are not followed. |
| `tree_job/branch_start.rs` | `POST /trees/{id}/branch_start`, the whole start of one branch in a single idempotent call for the `tree_branch_start` tool: add, open, node, bind, launch. An accepted start (started, queued or pending) may carry `advice` from `plan_shape.rs`. |
| `tree_job/budget.rs` | Stub, not implemented yet (wave 5): the admission budget of a tree's branches, per layer, with a docs branch costing nothing. |
| `tree_job/capped_notice.rs` | Tells the owner once per pending start (marker on the record) when it has stayed refused on the live-branch cap for over an hour; called from `retry_pending_starts`. |
| `tree_job/checklist.rs` | The node checklist close rule: a node closes only with all items `[x]` or one `[!]`. No database. |
| `tree_job/checkpoint_ctx.rs` | The `CheckpointContext` of a tree branch's checkpoint commit: the node (or branch), the goal as title, the tree id. Pure. |
| `tree_job/claim_release.rs` | Releases the path claims of a branch whose node is dead (failed or missing, branch still open/building/fixing/red) so `post_branch` does not refuse a live start with 409 for ever: `holder_is_dead` (PURE), `release_dead_holders`. |
| `tree_job/close.rs` | Stub, not implemented yet (wave 6): validating a tree node's close through `report` and `checklist` before `work_nodes::close`. |
| `tree_job/commands.rs` | The closed list of heavy commands the daemon runs for a leaf, scoped to its branch; anything outside it parks the node. |
| `tree_job/decision_kind.rs` | Classifies a tree decision by structure: a `[kind:<k>]` tag or the question header's wording; `wants_owner` and `governance_in_play` keep governance questions owner-only. |
| `tree_job/decision_run_context.rs` | What a decision run is told besides the question: parent and sibling nodes, master's recent log, and an owner or conductor precedent of the same question fingerprint (shown, never applied); also the 30 minute deadline after which a live run leaves the decision open. |
| `tree_job/decision_run_context_tests.rs` | Tests of `decision_run_context`: fingerprint, deadline, precedent lookup, family section, rendered prompt. |
| `tree_job/decision_tools.rs` | The daemon routes behind the `decision_list` and `decision_answer` MCP tools: `GET /tree-decisions` and `POST /tree-decisions/{id}/answer` (via `open::answer_and_relaunch`, origin `conductor`). Mounted by `http/nodes.rs`; tree-run keys never reach them. |
| `tree_job/decision_triage.rs` | TODO: say what this file is responsible for. |
| `tree_job/decision_triage_engine.rs` | TODO: say what this file is responsible for. |
| `tree_job/decision_triage_tests.rs` | TODO: say what this file is responsible for. |
| `tree_job/decisions.rs` | Parking a branch on an owner decision (`park`), resuming it on the answer (`answer`, state only; call `open::answer_and_relaunch` to also restart the node), and the decision list. `ask_ownerless` opens a decision tied to no tree job. |
| `tree_job/decisions_backfill.rs` | Background fill of `decisions.created_at` (copies `at` into unanswered rows that predate the column), registered with `backfill::register`. |
| `tree_job/decisions_page.rs` | TODO: say what this file is responsible for. |
| `tree_job/decisions_view.rs` | The open decisions of a tree as `GET /trees/{id}` shows them: each parked branch's question (and last run) put into the manifest, and the open decisions listed. |
| `tree_job/docs_paths.rs` | The rules of a docs branch: the paths it may write under the state dir's specs, spikes, plans and notes folders and the states it may end in. No database. |
| `tree_job/driver.rs` | The tree-job driver tick: advances every unfinished job one step per pass (gate a reported branch, fix a red one, queue or settle a merge, close finished nodes, land). |
| `tree_job/driver/blocked_base_tests.rs` | TODO: say what this file is responsible for. |
| `tree_job/driver/catchup.rs` | A red branch catches up before it is fixed: when the feature head is not an ancestor, `red()` merges it in through the VCS queue (no fix counted). Also parks when the same tests fail twice outside the fix's diff. |
| `tree_job/driver/catchup_tests.rs` | Test-only: the catch-up merge answering a red branch behind the feature branch (fix counter unchanged), and the repeated-red park, over a real repository and queue. |
| `tree_job/driver/conflict.rs` | Conflict bookkeeping of a branch merge: `conflict_attempts`, `note_unclaimed_conflict` (the grace stamp) and `park_if_unclaimed` (resolve in the tree after `RESOLVER_GRACE`, else park for the owner). |
| `tree_job/driver/fresh_gate.rs` | With `fresh_before_gate` on, brings a branch up to the last green integration tip through the VCS queue before its gate, once per sha; a predicted merge conflict or a dirty worktree skips it. |
| `tree_job/driver/fresh_gate_tests.rs` | Test-only: the pre-gate catch-up off by config, once per master sha, waiting on a red or unjudged tip, skipping on conflict or a dirty worktree, and spending a catch-up. |
| `tree_job/driver/gate_task.rs` | The gate task of one branch: started in its own task, at most one per `(job, branch)`, its verdict recorded under the job's lock and an ungated branch parked outside it. Persists the branch's wait start until a verdict and names the projects with a reserved gate turn. |
| `tree_job/driver/gate_task_tests.rs` | Test-only: a branch's gate wait start is stamped, kept on a "still running" answer and cleared by the verdict. |
| `tree_job/driver/red_hold.rs` | TODO: say what this file is responsible for. |
| `tree_job/driver/red_streak.rs` | Three gate reds in a row with one failure signature (fixer runs that end with no new commit count as reds) park the branch once with a triage question (no fixer relaunch); `note` words the streak for the watchdog's dead-run question. |
| `tree_job/driver/regate.rs` | Gates a `red` branch again when its head moved since the gate measured it (once per head; not while its run is live or a merge is queued). |
| `tree_job/driver/regate_tests.rs` | Test-only: a new head on a red branch is gated once; a live run holds it. |
| `tree_job/driver/resync.rs` | A branch held on an inherited red takes its base (parent or feature branch) through the VCS queue once the base is green, at most once per base sha, then is re-gated; a conflict goes to the resolver. |
| `tree_job/driver/resync_tests.rs` | Test-only: the resync queued once, none while the base is red, no loop, re-gate after the merge and the conflict resolver, over a real repository. |
| `tree_job/engine.rs` | Stub, not implemented yet (wave 5): the branch state machine and the grouping of branches by width and path overlap. |
| `tree_job/failed_list.rs` | The failed tests of a red gate grouped by file for the fix leaf: the list the gate summary printed, else one built from test ids (30 named plus total, byte-capped). |
| `tree_job/feature_fresh.rs` | Brings an existing feature branch up to date with the integration branch before a tree opens a branch from it, by fast-forward or a ref-only merge, refusing with a clear reason on a conflict. |
| `tree_job/feature_ref.rs` | Makes sure a live tree's feature branch exists before the driver merges into it, recreating it from the integration branch when that loses nothing, else saying why not so the caller parks naming the missing ref. |
| `tree_job/fence_scope.rs` | What the path fence counts against a branch: drops files identical to the default branch and formatter-only rewrites, lists shared append-only files, and decides when a small unowned out-of-path set is auto-widened. Pure helpers. |
| `tree_job/final_report_answer.rs` | Answering the watchdog's "final report that nothing acted on" decision acts on the node's standing `done` report (re-gates a red branch, closes a closable node) instead of starting the agent again. |
| `tree_job/final_verify.rs` | What the driver does with the queue's whole-tree verify at the landing tip: a red gate restarts the root node as a fix run carrying the failing tests, counted on the `Kind::FinalFix` ladder before the owner is asked. |
| `tree_job/fix_prompt.rs` | The prompt of a gate-fix relaunch: the findings of a branch's last red gate and the suffix that tells the node what to do about them (a formatter failure gets its `cargo fmt` command). |
| `tree_job/gate.rs` | The production gate of a tree branch: at most one verify ticket per branch and HEAD, remembered on the branch and read or awaited by the next gate instead of submitting again. |
| `tree_job/gate_preexisting.rs` | A red that is not the branch's: its groups are already red on the base and nothing in it names a file the branch changed, so no fix relaunch is spent on it. |
| `tree_job/gate_queue.rs` | Admission of tree gates: at most `gates.max_inflight` (default 3) branches hold a turn to submit a gate, given up while its verify ticket runs; the rest wait by class with ageing, and a project with a capacity reserve keeps one turn. |
| `tree_job/gate_queue_tests.rs` | Test-only: the gate queue's class ordering, ageing and `max_inflight` cap (6 ready, 3 granted, the 4th starts when one releases), reserved turns, age kept on re-queue and a turn freed while gates wait on tickets. |
| `tree_job/gate_summary.rs` | What the owner's inbox shows about a stopped branch: the failing lines of a gate log (taken from the whole log, not its tail) and the reason a node gave for stopping (taken from its report), and the parsed `GateFailure` stored on a red gate entry. |
| `tree_job/gate_tests.rs` | Test-only: tests for the per-branch gate ticket dedupe (`gate.rs`). |
| `tree_job/ghosts.rs` | The branches a refused start left behind: `is_ghost_of` (PURE), `same_shape`, and `clear_ghosts`, which takes them out of the way of a later start by the same caller. |
| `tree_job/handoff_park.rs` | Owner question for a handoff chain that cannot go on: `park_chain` parks the nearest branch-topping ancestor of the handed-off node, once per node and cause. Called from `conductor/sweep.rs continue_handoffs`. |
| `tree_job/handoff_recover.rs` | When a leaf run has ended with its node still open, reads the node's handoff file and, if it is a valid `Status: done` report, records it as `node_close` would so the gate starts; otherwise the driver falls through to rescue or an owner decision. |
| `tree_job/heartbeat.rs` | What renews a tree node's watchdog lease: `beat_run` (throttled to one write per run per 5 min) from every PreToolUse and admit call, `while_waiting` around a hook ask wait, and a per-attempt `Watch` that reads the live transcript for stdout growth or an open tool call. |
| `tree_job/http.rs` | Stub, not implemented yet (wave 6): the local `/trees` routes. |
| `tree_job/idle_watch.rs` | Sweeps tree branches idle past `tree.stale_minutes`: resumes answered decisions, starts missing fix runs and waiting starts, escalates dead waits once; only notes a cap-0 pause. |
| `tree_job/idle_watch_tests.rs` | Tests of `idle_watch`: one per idle rule, the cap-0 pause and the live-run guard. |
| `tree_job/infra_red.rs` | Classifies red gate failure lines as infrastructure (pool timeout, locked database, os error 32/5, nextest TIMEOUT/SLOW, broker exit 75/76) or the branch's own: `split`, `Split::is_all_infra`, `report_section` (mixed red's fix prompt), default `gates.infra_retries`, retry `Branch.extra` keys. |
| `tree_job/infra_red_tests.rs` | Test-only: tests for `infra_red.rs` and `retry::infra_red_step`. |
| `tree_job/inherited_wait.rs` | Whose red a branch gate's is (a failing file in the diff, or none named: the branch's), and the hold that keeps a branch with its base's red waiting: no fix, decision, merge or slot. |
| `tree_job/journal_facts.rs` | The daemon-written facts of the tree journal: branch start, runs, gate verdicts, parks and unparks with their reason, decisions and who answered, path widening, brakes, merge and abandon, appended through `tree_journal::append`; a failed append is logged and never breaks the main path. |
| `tree_job/kept.rs` | `GET /worktrees/kept`: per project, every worktree but the main checkout and every daemon-owned branch (`tree/*`, `fix/ticket-*`, `nucleos/run-*`) with why it is kept (`in_use`, `dirty`, `not_proven`, `removable`), computed on demand under a git deadline; removes nothing. |
| `tree_job/key_precheck.rs` | Before a branch gate starts: a branch that adds a key of the project's declared `unique_keys` the integration branch already uses is answered as a red the fix run renames, so no doomed test run takes a broker slot. Fail-open. |
| `tree_job/ladder.rs` | The one autonomy ladder for every retry limit of the tree driver: per kind it retries after a backoff, then runs one diagnose-and-decide rescue, then parks. Call sites keep their own persisted counts. |
| `tree_job/ladder_view.rs` | The `ladder` key of `GET /trees/{id}`: per branch with a gate fix since the owner's last answer, `{fixes, fix_cap, rescued}`, counted the way the driver counts them. |
| `tree_job/land_conflict.rs` | A tree landing that conflicts with the integration branch (ticket #245): the grace keyed to the land request id, one attempt plus an in-tree resolve-conflict run when it runs out, and the `conflict:<feature>-><integration>` ticket. |
| `tree_job/land_owner.rs` | A tree landing the queue paused as `awaiting_owner` (ticket #543): one owner-only decision per request and test map, its `approve`/`reject` answer carried to the queue, closed as obsolete when the request is decided elsewhere; no stall while it waits. |
| `tree_job/land_resolver.rs` | What the conflict resolver did with a landing's vcs request, as the tree driver reads it: whether the resolver loop still owns the request, and the bounded count of conflicts that came back only because the integration branch moved. |
| `tree_job/landing.rs` | Stub, not implemented yet (wave 6): gates, merge and land of a tree, with the reviewer's findings kept as data in the manifest. |
| `tree_job/lifecycle_acceptance_tests.rs` | Test-only (declared from `engine.rs`): the root's resume over the store keeps the owner's dirty files and every branch as they were, and a top-level branch node closes only at `merged` while children can hang under it. |
| `tree_job/machine_dirs.rs` | This machine's dev home, outside any project (`dev_home`). Re-exported by `tree_job::open`. |
| `tree_job/manifest_cache.rs` | A process-wide cache of parsed tree jobs for `store::load`, valid while the job's `tree_job_rev.rev` (bumped by triggers on every write path) is unchanged; it saves the 260 KB manifest read and parse of the driver tick's repeated loads. |
| `tree_job/merge_base.rs` | `POST /trees/{id}/merge-base` (MCP `tree_merge_base`): merges a held branch's base into it through the VCS queue, instead of a leaf's `git merge`. 404 unknown job/branch, 409 finished or not held; a repeat replays. |
| `tree_job/merge_gate.rs` | Before a green branch is submitted: merges the target's tip into the leaf branch in its own worktree (a conflict returns to the same node as a resolve-conflict run) and holds a source/target pair that keeps failing in the queue. |
| `tree_job/merge_recovery.rs` | What the driver does when a green branch does not merge: backs a passing-cause refusal off on the `Kind::Merge` ladder and resubmits, and restarts the branch's node as a resolve-conflict run for an unclaimed conflict. |
| `tree_job/mod.rs` | Tree jobs (migration 0262): the daemon-side driver of a tree of work nodes, from manifest to landing. Module root; declares the submodules and holds no logic. |
| `tree_job/model.rs` | The durable tree manifest: the serde port of `tree_state.py`'s branch and manifest shapes. |
| `tree_job/nested_prompt.rs` | The preamble an orchestrator branch's agent gets on top of its task: its depth, its own node id, how to split with `tree_branch_start`, the 25% floor and the depth limit; pure text. |
| `tree_job/nesting.rs` | Parent/child reads over the manifest (ancestors, children, settled), `decide_kind` (an orchestrator that is pointless, refused or at the depth limit becomes a leaf) and the node-table reads `branch_start` needs. |
| `tree_job/nesting_e2e.rs` | `#[cfg(test)]`: end-to-end adaptive depth over a real repository, worktrees, the `branch_start` and `GET /trees/{id}` routes and the driver with a scripted gate (regression, descent, rescue, max-depth degrade, overlap). |
| `tree_job/no_change.rs` | A code branch that changed nothing: why (`no_change_reason`), the `no_change` record beside its park, and `parked_as_no_change`, which the driver runs before it gates or merges a branch. |
| `tree_job/no_change_auto_tests.rs` | Tests for dropping a branch whose work is already on its merge target (`present_on_base`). |
| `tree_job/node_run.rs` | Stub, not implemented yet (wave 5): keyed idempotent transitions over `tree_transitions`, launching a node's agent, and reconciling `running` nodes whose run is gone. |
| `tree_job/obsolete.rs` | Closes decisions that can no longer act on an answer (status `obsolete` plus reason, never deleted): hooks `close_tree` and `close_parked_decision`, and `sweep_obsolete` for orphans the hooks missed. A decision its branch is still parked on is never touched. |
| `tree_job/open.rs` | Opening a branch: `open_branch` (worktree, links, admission), `bind_branch` (node to branch), `routes()` for `/open` and `/bind`, the stored launches (`tree_launches`) and the relaunches `relaunch_resumed` and `answer_and_relaunch`. |
| `tree_job/open/tree_config.rs` | The project's `tree.base_branch` and `tree.links`: from `<state_dir>/project.yaml`, else from `speed.yaml`. |
| `tree_job/orphan_dead_run_tests.rs` | Tests of the watchdog's dead-run net: a leaf, a top with and without a final report, the grace, once per run, and a node bound to no job. |
| `tree_job/owner_notice.rs` | Tells the owner a tree is waiting: `announce_park` writes a `tree_needs_owner` notice straight to the feed (summary cut to 300 chars); errors are logged, never returned. Called by `driver::advance` once per new decision. |
| `tree_job/park_heal.rs` | Parks nobody can answer: `heal_orphans` resumes to `green` a branch parked from green whose decision is no longer open, and `surface_stale` opens one ownerless `stale-park-<job>` decision when all unfinished branches are parked for 24h. `sweep` runs both, fail-open. |
| `tree_job/park_withdraw.rs` | A parked branch gives up its queued verify work: `sweep`, run by `decisions::park` after it commits, calls `verify::broker_wait::withdraw_queued` for every gate ticket of a parked branch and forgets a ticket that lost a unit, so the resumed gate submits afresh. Executing units are left alone. |
| `tree_job/partition.rs` | The leaf-or-orchestrator rule (`classify` against `leaf_budget`) and the 25% fold of tiny pieces; pure, no database. |
| `tree_job/path_fence.rs` | The path fence of a leaf, checked before its green branch merges into its parent: every changed file must match the branch's declared `paths`, and a new migration must not reuse a number the parent already has. Pure `check_leaf_diff`. |
| `tree_job/pause.rs` | The tree side of the per-project pause: paused projects' tree jobs hold, and runs the pause cuts are marked and relaunched after the unpause. |
| `tree_job/pause_tests.rs` | Tests of `pause`: a paused tree holds, a pause-cut run resumes after the unpause, no stall decision, a paused create records no failure. |
| `tree_job/pending_deletions.rs` | Carries out a leaf's `## Pending deletions` in its branch worktree before the checkpoint commit (`at_work`): only relative paths inside the branch's owned paths are removed, others are skipped with a logged reason. Never fails the checkpoint. |
| `tree_job/pending_order.rs` | The project-wide order of pending starts: a start competing for a project-wide cap yields to older eligible starts of other trees (oldest `queued_at` first), and a start waiting over two days is announced once in the feed. |
| `tree_job/pending_rebase.rs` | `POST /trees/{id}/pending-rebase` (MCP `tree_pending_rebase`): re-points the base of a pending start to another branch or the feature branch, under the job lock. 409 once opened or for an invalid base. Owner-level only. |
| `tree_job/pending_start.rs` | The driver's replay of pending branch starts (`manifest.extra.pending_starts`): a start the disk refused is retried once the disk admits it, a start waiting for a base waits until the base merges, and one whose base was dropped is dropped with it. |
| `tree_job/plan_shape.rs` | Warnings, never refusals, about a tree's plan (unexplained `base`, pure chain of parts) and the `parallelism_possible` its base forest has allowed, next to `parallelism_observed`, the most branches of the tree ever live at once (noted after each accepted start). |
| `tree_job/planned_routes.rs` | Planned branches (unmerged or pending) and the routes they add; writes `.nucleos-planned-routes.json` into a branch worktree before its gate, never the main checkout. |
| `tree_job/prompt_builder.rs` | The one builder of a tree node's prompt (`build_node_prompt`): owns the headless preamble and the composition formats, returns the text with its blocks and `HARNESS_VERSION`. The model and engine are carried and never change the text. |
| `tree_job/prompt_builder/tests.rs` | Golden tests of `prompt_builder` per launch kind (byte-for-byte), plus the check that nothing else uses `HEADLESS_PREAMBLE`. |
| `tree_job/queue_order.rs` | Owner-reorderable pending start queue: stores the owner rank on a tree manifest, lists waiting trees in start order and moves one to front/back/rank; serves `GET /trees/queue` and `POST /trees/{id}/queue_move`. |
| `tree_job/queue_order_tests.rs` | Tests for the owner queue order: lane and rank sorting, move front/back, refusal of non-waiting trees, routes and next-sweep admission. |
| `tree_job/registry_wait.rs` | A tree waits for a project registry repair instead of failing on `no_project`: recognises the refusal in a `workflow_sync` answer, grows the pause between retries, and bounds the wait by `WAIT_BUDGET`. |
| `tree_job/relaunch.rs` | Starting a node's agent again: the stored launches (`tree_launches`) and the relaunches built on them, `relaunch_resumed` at boot and `answer_and_relaunch` for every entry point that answers a decision. Re-exported by `open`. |
| `tree_job/report.rs` | A node's report: parse it, list what makes it unacceptable, and render it as a handoff. No database. |
| `tree_job/rescue.rs` | One bounded autonomous rescue before the driver asks the owner: a node that ended `blocked`/`failed`, or a gate still red past the fix cap, is started once more with the failure evidence in its prompt (key `rescue-<run>`, one per node since the owner's last answer). |
| `tree_job/resume_queue.rs` | TODO: say what this file is responsible for. |
| `tree_job/retry.rs` | Bounded retries of the tree driver: a gate that keeps measuring nothing, a landing that keeps failing or waits on a resolver nobody runs, and a green branch that waits on a base that will not merge. Each has an allowance persisted in the manifest; past it the owner is asked once. |
| `tree_job/retry_auto_tests.rs` | Test-only: the parks the driver settles itself before opening a decision (`retry::classify_park`, `resolve_open_parks`): stale base, fence refusal from the base, infrastructure red, lock; answered with origin `driver`/`auto`. |
| `tree_job/root.rs` | The root node of a tree job: its worktree on `tree/<id>/root`, and the run that plans the job. |
| `tree_job/root_disk.rs` | What the root start does with a refusal the disk alone caused: parse the figures out of the error, retry, and after `DISK_START_CAP` refusals ask the owner once with the GB needed. No database. |
| `tree_job/root_orphan.rs` | The worktree a failed root start left behind: `clear` takes its links off without following them, then removes it before the retry. The finished-tree sweep treats a directory with no `.git` as a leftover, never running git in it; `live_tree_worktrees` lists the paths of unfinished trees. |
| `tree_job/root_pending.rs` | A tree job whose root run has not started yet: the `root_start` marker in `manifest.extra` that `POST /trees` leaves when the start is refused, and the driver retry that clears it. |
| `tree_job/route_names.rs` | The HTTP routes a branch's goal and prompt name, parameters written `{}`, and whether `core/src` on a revision already serves one (`git grep`). |
| `tree_job/route_order.rs` | A shell-only branch that names a route an unmerged branch adds gets that branch as base; another base is refused with 409. |
| `tree_job/run_end.rs` | Settles a tree node on the end of its run: a listener on the `Topic::Runs` wake runs `reconcile_running` a moment after any run ends, so the node closes with its run. The sweep keeps calling `reconcile_running` as the backstop. |
| `tree_job/self_check.rs` | The extra writable directories a tree leaf run is granted to self-check through `scripts/heavy.py`: heavy's state dir, the run's log dir, the cargo target pools and the dev scratch. |
| `tree_job/session_wake.rs` | Wakes the session that launched a tree when it landed, was held or abandoned, or has an owner decision open past 30 s: `scan` enqueues `session_wakes` rows, `deliver_pending` sends them to the live session or `conductor::resume::resume_with`. |
| `tree_job/shared_rows.rs` | Adds the test groups a leaf declared under its handoff's `## Shared rows` to `nucleos.tests.yaml` in its branch worktree before the gate, committed as the daemon; malformed, duplicate or out-of-paths blocks are skipped with a logged reason. |
| `tree_job/slots.rs` | Whether a new branch may start: the branches that hold a slot, the per-tree and project-wide caps (`tree:` of `speed.yaml`), the growth still to be taken from the disk and the path overlap outside the base chain. Re-exported by `tree_job/http.rs`. |
| `tree_job/spawn_death.rs` | Whether a run failed with no output on a permanent spawn error (read from `runs.stderr`); `wrap` then parks the node's branch through the watchdog instead of relaunching it, and the driver asks the owner instead of starting a rescue run for it. |
| `tree_job/split_wait.rs` | Whether a branch has children (a child branch in any state, or a start queued under `pending_starts`) and whether it must still wait for them; `close` records a top node's `split` report only with a child, and the driver keeps such a branch waiting. |
| `tree_job/stale_rollup.rs` | Gate of the `stale-park-<job>` owner question: each parked branch is Pending (its decision run is still to come or in flight), OwnerBound (owner-only kind, failed run, caps spent) or Neutral (waits for a sibling); the owner is asked only when something is owner-bound and nothing pending. |
| `tree_job/stall_resume.rs` | Answering a stall question resumes the parked branches it names: each one goes back to its pre-park state (through its own open park decision when it has one) and its node is relaunched, or queued by `resume_queue` when no slot is free. |
| `tree_job/stalled.rs` | The stalled-tree detector, run by the driver tick after each pass: a job with no live run, no open decision and no change for 30 minutes gets a feed line (`work_tree_stalled`) and walks the ladder (`Kind::Stalled`): nudges, one rescue run, then an owner decision. |
| `tree_job/standing_answers.rs` | Standing answers (origin `auto_default`, from `auto_default::sweep`) to questions whose answer never varies: a path-fence refusal widens the branch, "produced no change" drops it, "ticket launched twice" keeps the latest. Blocked and gate-failed questions are never answered. |
| `tree_job/start_log.rs` | What `branch_start` records besides the branch: estimate, descent and degrade reason on the branch's `extra` (written once, with the `work_tree_descent` feed line) and every refusal as a bounded list (`manifest.extra.start_refusals`, newest 50). |
| `tree_job/store.rs` | Durable storage of tree jobs: one `tree_jobs` row per job, with its manifest as JSON text. |
| `tree_job/superseded.rs` | `is_stuck` (a live tree with an open decision, or a land record at `LAND_ATTEMPTS`) and `supersede` (finishes the job with `landing = "superseded"` plus the reason, closes its open decisions; touches no git). Called through the `TreeLauncher` seam by `spec_backlog::stuck_audit`. |
| `tree_job/tests_manifest_append.rs` | The one governance exception of the path fence: `appends_only(master, branch)` is true only when `nucleos.tests.yaml` is master plus whole new groups, and `widen_ok` lets the driver widen such a diff without asking. Pure helpers. |
| `tree_job/ticket_end.rs` | The end of a ticket's tree: closes the ticket (fixed by <tree id>) when its tree lands, reopens it when the tree is abandoned or its landing is held. Fail-open. |
| `tree_job/update.rs` | `PATCH /trees/{id}`: edits `priority` (VIP cap as at launch), `after`, `land`, `engine`, `title` and `purpose` of a live tree under the job lock, one write, a feed line per change; any other field is 422, a finished tree 409. |
| `tree_job/waits_for.rs` | A `waits-for: <branch>` blocked reason opens no decision: the branch parks (`park.waits_for`) and `release`, called by the driver, relaunches it when the sibling and its subtree have landed. An unknown or dropped sibling takes the blocked path. |
| `tree_job/watchdog.rs` | Keeps a running node from being left without a session: starts a branch node with no run, ends a run whose lease expired so `wrap` relaunches it, backs off failed relaunches, and after 4 failures parks the branch (a leaf fails instead). |
| `tree_job/worktree_heal.rs` | Makes a node worktree again when it is gone at launch (a spawn there fails with os error 267): from its git branch, else from the feature branch. |
| `tree_job/wrap.rs` | Wrapping up a node run that already reported, and starting a branch node again when its run ended with a handoff or died without a report; a run the watchdog ended is relaunched under its own `watchdog-` chain, not the died cap. |
| `tree_job/wrap_auto_tests.rs` | Tests for closing a node that kept ending as done when its branch has commits and a report (`finished_despite_ending`). |
| `tree_journal/briefing.rs` | The deterministic briefing (no LLM): finished, merge-ready, waiting-on-owner, failed, brakes and spend by origin for a window, stored as a snapshot. |
| `tree_journal/facts_runs.rs` | Daemon-written journal facts, no LLM, best effort (a failed write only warns): run opened/closed with tokens and cost (`sync_closed_runs`, idempotent), decision asked/answered with its author (owner, conductor, auto), `widen_paths` grants and brakes (hourly, daily, breaker, plan pause). |
| `tree_journal/http.rs` | `GET /trees/{id}/journal` and `GET /trees/{id}/branches/{branch}/journal`: read-only journal entries, oldest first, with `since_seq` / `since` / `limit`; unknown tree is 404. |
| `tree_journal/mod.rs` | The tree journal (table `tree_journal`, migration 0356): append-only per-tree `seq`, `append` / `list`, the kind constants (agent and daemon), the agent-entry checks (fixed kinds, 300 characters, 50 per node), and `gate_summary` (first line of a gate `failure_digest`, about 200 characters). |
| `tree_overview/mod.rs` | The read-only trees overview for the shell's Trees screen: per open or recent tree its title, state, cost, open owner decisions, branches with the latest node summary, gate summary and newest journal entries. Writes nothing. |
| `tuner/gates.rs` | The gates at the application point: untouchable invariants, privilege ceiling (union of the project's existing bundle agents; a new capability goes to the `loadout` request flow), provenance (untrusted-content evidence means proposal only) and fixed-mode params (suggestion only). |
| `tuner/gates/tests.rs` | Tests for each gate and for the tier classification. |
| `tuner/gates/tier.rs` | Tier classification by allow-list: manifest-declared params are tier 1, project-local paths and overlay targets tier 2, shared scopes tier 3 or rejected. |
| `tuner/materialize.rs` | Writes knowledge of kind skill/subagent to `.claude/skills` / `.claude/agents` only on an `Apply` verdict of the gates; never overwrites a hand-edited file (hash of what the tuner wrote); a subagent must name its tools. |
| `tuner/materialize/tests.rs` | Tests for the materialization: paths, gates, ceiling, provenance, hand edits. |
| `tuner/mod.rs` | Generic tuner gate: `evaluate(&Change, &Ceiling)` returns a `Verdict` (apply, proposal with a `ProposalReason`, or rejected). Pure; no project-specific key. |
| `tuner/proposals.rs` | Tier 3 (and untrusted) changes prepared as a `Proposal` with measurements of the four metrics for the owner; no apply path. |
| `tuner/proposals/tests.rs` | Tests for proposal preparation and rendering. |
| `unique_keys/alembic.rs` | Minimal Alembic reader: revision/down_revision lines and multiple-heads detection. |
| `unique_keys/applied.rs` | Applied helper: on the base branch, in any tag, or in a declared environment. |
| `unique_keys/config.rs` | `unique_keys` schema parsed from project.json. |
| `unique_keys/detect.rs` | Pure detector: `detect(set, base, branch)` returns collisions and gaps with a recipe hint per kind. |
| `unique_keys/django.rs` | Minimal Django reader: `dependencies` / `replaces` lists and the heads of each app. |
| `unique_keys/glob.rs` | Path glob matching for unique-key sets. |
| `unique_keys/mod.rs` | Unique-key collision detector module root and public API. |
| `unique_keys/tests.rs` | Unit tests for the unique-key detector. |
| `unique_keys_bootstrap/mod.rs` | Read-only bootstrap proposal of `unique_keys` sets for owner approval: `propose` and its rendering. |
| `unique_keys_bootstrap/recognise.rs` | Recognises each migration tool from a repository listing and builds the proposed sets and recommendations. |
| `unique_keys_bootstrap/scan.rs` | Read-only repository listing grouped by directory, skipping dependency and build folders. |
| `unique_keys_bootstrap/tests.rs` | One sample project per tool, plus the read-only and false-positive tests of the bootstrap proposal. |
| `unique_keys_recipes/mod.rs` | TODO: say what this file is responsible for. |
| `unique_keys_recipes/plan.rs` | TODO: say what this file is responsible for. |
| `unique_keys_recipes/run.rs` | TODO: say what this file is responsible for. |
| `unique_keys_recipes/tests.rs` | TODO: say what this file is responsible for. |
| `verify.rs` | Parent of `verify/`. The `verify` / `verify_status` tools: resolves the worktree and base, asks `verify_plan` for units, answers from the green cache (`verify_store`), queues the rest on `verify_exec` and hands back a ticket derived from `verify_runs`. |
| `verify/batch.rs` | **Pure.** Which commits one post-merge gate covers: `decide` answers idle, mark-covered or start a batch from the target's tip, last green, last attempted and the first-parent commits since. No I/O; driven by `verify_postgate_worker`. |
| `verify/bisect.rs` | **Pure.** Which merge of a red batch broke a group: a stepper over the first-parent merges since the last green; `next` asks for one sha or answers the verdict, `record` takes green, red or inconclusive. Runs and reverts nothing. |
| `verify/broker.rs` | The heavy-command broker side of a verification unit, split out of `verify/exec.rs`: the argv prefix a unit runs behind, how long the broker may keep it queued, and the requeue bound. Exit-code verdicts live in `verify/exit_status.rs`. |
| `verify/broker_wait.rs` | Whether a running unit's current command waits in the broker queue, from its output lines: the leaf capacity rule (`holds_slot`), `is_queued`, and `withdraw_queued` for units that only wait. |
| `verify/caller.rs` | Who asked for a verification and on what terms: `Caller` with its queue priority, request label, `requested_by` and unit timeout, `may_read` for ticket visibility, and `GateTerms` for daemon gates. Decides nothing about what runs. |
| `verify/cancel.rs` | `POST /verify/cancel {id}` (control/admin only) and the per-live-unit cancel handles that `run_unit` selects on. Queued and running units end `errored` with a `cancelled:` note; finished is 409, unknown 404. MCP tool `verify_cancel`. |
| `verify/doomed.rs` | Ends queued units of gate tickets that are already red: `sweep` runs in every `Executor::start_ready` pass and ends a unit `superseded` only when every request referencing it is such a red gate. Running units are left alone. |
| `verify/ended_run.rs` | Ends the queued units of a verification whose asking run can no longer read the result (`cancel_ended_run_queued`): a gone or unfinished run, or a completed run whose wake can no longer be served. Live wakes keep their units. |
| `verify/evidence.rs` | The proof a tree was verified: `Evidence` and `covering_request` (the newest passed `verify` request that measured a tree from an accepted base), and `annotate_red_target`, which notes failed units already red on the project's target branch. |
| `verify/exec.rs` | The daemon's verification executor: a persisted queue of verification units (`verify_runs`), picked by `verify_sched::pick` under a machine-wide weight capacity. `Executor::submit` queues or joins a unit and `run_executor` is the worker loop. Keeps reserved gate units free. |
| `verify/exec/gate_anomaly.rs` | The doomed-step rule of a running verify unit: stops a step whose failure ratio is above 20% or whose finished tests ran over 2.5x their recent green durations (`NUCLEOS_GATE_ANOMALY=0` turns it off). |
| `verify/exec/gate_anomaly/pace.rs` | The per-test pace model of the doomed-step rule: `record` folds the durations of a green step into `gate-durations.json` (last 5 per test, longest 3000 tests per step), `expected` reads their medians, and `Pace` sums actual against expected time over the finished tests that have a history. |
| `verify/exec/gate_reserve.rs` | The executor's side of the per-project gate reserve (`autopilot_state.reserved_gates`): `configured` reads it, `add`/`remove` keep the per-project unit counts, `log_held` logs the wait reason. The rule is `verify_sched::reserve_filter`. |
| `verify/exec/heavy_reserve.rs` | Hands a project's gate reserve to `scripts/heavy.py`: a brokered unit of a project with `autopilot_state.reserved_gates` above 0 gets `NUCLEOS_HEAVY_PROJECT` and `NUCLEOS_HEAVY_RESERVE`; a failed read sets neither. |
| `verify/exec/orphan_reaper.rs` | The orphan reaper of the verification executor, split out of `verify/exec.rs`: `Executor::reap_orphans` ends every `running` row no task owns, requeueing it or marking it `errored` once interrupted too often or long past its timeout. |
| `verify/exec/stall.rs` | The stall rule and hard ceiling of a running verify unit (`StallWatch`: no CPU and no output for a window, queued time excluded) and its gate log, `verify-logs/verify-<id>.log`. |
| `verify/exec/warm_sweep.rs` | The warm-state sweep of the verification executor, split out of `verify/exec.rs`: `sweep_caps` (machine and per-project disk caps), the `Sweeping` single-flight mark and `sweep_once`. |
| `verify/exit_status.rs` | How a finished verification unit's process maps onto a row: the heavy broker's exit codes (spawn failed 71, queue timeout 75, stall 76), the Windows process-creation exit codes, and the status, tail and infra reason recorded for an outcome. Split out of `verify/exec.rs`. |
| `verify/failures.rs` | Per-test failure ids read from a runner's output: `extract` runs on the full output before the tail is cut and its result goes to `verify_runs.failed_tests`. Covers libtest, cargo-nextest, pytest, vitest and `go test`; anything else, a count mismatch or a truncated output yields `None`. |
| `verify/fingerprint.rs` | A verification unit's fingerprint (scheme `fp2`): map version, the group's entry and env, the content of the files it reads and the toolchain id. Equal fingerprints mean a green result is reusable. |
| `verify/finish_retry.rs` | `verify_runs::finish` retried on a transient SQLite error (`database is locked`, `pool timed out`): 5 tries, 50 ms doubling capped at 400 ms, then the caller logs. Keeps a finished unit from staying `running` when the database is briefly busy. |
| `verify/flake.rs` | A red that is not the branch's although the base is green: `quarantine_note` answers when every failed test also failed in at least two other worktrees in 24 h; it opens a `topic:flaky-<test>` ticket and the gate takes `Inherited`. |
| `verify/flaky.rs` | Whether a red verification unit is flakiness: the verdict of a rerun on the same sha, per-group flake rates and the class of one red, over `verify_runs` rows. Pure apart from the `history` read; nothing calls it yet. |
| `verify/gate_crates.rs` | `NUCLEOS_GATE_CRATES` for a branch unit of the `core` gate script: the crate closure `scripts/gate-diff.sh --dry-run` prints, only when the worktree's copy matches the project root's. Never for post-merge, probe, recheck or bisection runs. |
| `verify/gate_tier.rs` | `NUCLEOS_GATE_TIER` of a verify unit: `fast` for a dev gate whose project has a post-merge gate, else `all`; a `fast` unit's fingerprint is marked so no `all` request, cache read or tree proof reuses its green. |
| `verify/guard.rs` | **Pure.** Whether a shell line is a verification use under a project's test map (a `tools:` program, a `gate_entrypoints:` script or a gate command by exact argv). Decides nothing; `verify/observe.rs` records what it finds. |
| `verify/handlers.rs` | The HTTP handlers `POST /verify` and `POST /verify/status`: turn a request into `submit` / `wait_ticket` / `read_ticket_with`, decide who may read a ticket and how long a `wait` is held, mark a verdict seen and spawn the wake watcher. |
| `verify/ide_box.rs` | The liveness half of the IDE verify box: an in-memory `Liveness` registry keyed by worktree path, `record_beat`, and `POST /verify/box/beat`, recorded only when `autopilot_state.ide_verify` is on (else 409). Control or admin key only. |
| `verify/inherit.rs` | Telling an inherited red from the session's own: the pure `decide`, then `apply`, `ensure_fresh` and `refresh_master_red`, which read git and the claims store. |
| `verify/inherit/split.rs` | The id-by-id split of a red against the master incident: the per-unit `inherited_ids` / `own_ids`, the tree gate's ticket view that keeps only the own ids, and the "fixed on the integration branch, merge it" note for a stale base. |
| `verify/live.rs` | The live view of `capacity` and `unit_timeout_seconds` for the verify executor: each read asks a `Source` for the current config; a valid answer becomes the new last-good value, an invalid one is logged and ignored, and no answer keeps what was there. |
| `verify/merge_base_proof.rs` | TODO: say what this file is responsible for. |
| `verify/no_fail_fast.rs` | `NUCLEOS_GATE_NO_FAIL_FAST=1` for the units of a tree job's branch gates and fix re-gates only, so one red gate names every failing test; post-merge, probe, flake-check and bisect units get nothing. |
| `verify/observe.rs` | The `verification_observations` table: one row per verification command an unattended worktree run executed itself, and `deviation` (metric 7) over those rows against the project's `verify` units; best effort, never decides. |
| `verify/plan.rs` | **Pure.** The decision half of `verify`: `plan` turns a map, the changed paths and `kind`/`scope` into units; `assemble` turns a stored request plus its `verify_runs` rows into the ticket a caller sees. No disk, DB or process, so the whole decision table is tested without a daemon. |
| `verify/postgate.rs` | The `postgate_state` table: per project, the post-merge gate's last green and attempted sha, the gate running now, red groups, the red-handling phase and the revert of a confirmed culprit, all by compare-and-set. `start_beside_red` gates a tip beside an open red. Driven by `verify_postgate_worker`. |
| `verify/postgate/revert.rs` | The revert columns of `postgate_state` (`revert_merge_sha`, `revert_request_id`, `revert_sha`, `fix_branch`) and their compare-and-set writers: `restart_revert`, `set_revert_request`, `record_revert`, `fail_revert`, `set_fix_branch`. Re-exported by `verify/postgate.rs`. |
| `verify/postgate/unmeasured.rs` | The retry ladder of a post-merge tip whose gate measured nothing: `unmeasured_retry_due` (1 immediate re-gate, then the tree driver's 1/5/15/30/60-minute waits from the row's age), `abandon_launch_failed`, and the one feed line to the owner once the ladder is spent (`retry_or_tell`). |
| `verify/postgate_worker.rs` | Parent of `verify/postgate_worker/`. The post-merge gate worker: `tick` runs the full gate for projects with `gate_after_land`, records green/red, then handles a red one action per tick (recheck, bisect, report, revert). Keeps gating the newest tip beside an open red. |
| `verify/postgate_worker/automation_emit.rs` | The `local_green` event of the project automations: without a release branch, the green sha of the integration branch is what a `push` rule answers. No state of its own; a firing is recorded once per rule and sha, so re-emitting the same green queues one push. |
| `verify/postgate_worker/correction.rs` | The correction loop for a reverted postgate culprit; its attempt count and 10-minute wait live in `backoff_store` (kind `fix`, key `<project>/<fix_branch>`), so a restart keeps them. |
| `verify/postgate_worker/correction_backoff.rs` | Tests of the correction run's durable backoff: count, wait and key survive a restart (a new handle on the same database). |
| `verify/postgate_worker/incident.rs` | The `master-red` incident of the post-merge gate: mirrors the gate's red in `task_claims` (fail-open writes), opens `fmt:<target>:<group>` tickets for failed format steps, and closes them when the gate is green. |
| `verify/postgate_worker/promotion.rs` | After the post-merge gate closes green, enqueues the daemon-only promote op that moves the last green integration commit onto the release branch. |
| `verify/postgate_worker/reconcile.rs` | Reconciles an opened correction run while the gate is still red: waits on a live or parked lineage, marks `correction_landed` on a landed one, reopens one that ended unlanded and releases `master-red` after the last attempt. |
| `verify/postgate_worker/reconcile_tests.rs` | Tests of the correction run's reconciliation: reopen from tip, parked lineage, landed and unmeasured, give-up and no reclaim, attempt count, restart. |
| `verify/postgate_worker/red.rs` | Handling of an open red: `handle_red` follows or starts the recheck or bisect probe, `settle` records how it ended, `bisect_step` rebuilds the bisection from the stored probes, `report_red` stores the verdict and the feed line (and queues the revert when `revert_on_red` is on). |
| `verify/postgate_worker/repro.rs` | Reproducing the red at the culprit before it is reverted: one gate run at that sha whose failed units are compared with the steps of the red; if the red does not come back, nothing is reverted and the incident says "not reproduced". The run in flight is kept in memory per project. |
| `verify/postgate_worker/revert.rs` | Reverting a confirmed postgate culprit. |
| `verify/postgate_worker/side_gate.rs` | The one tip gate beside an open red, in its own `.tip` worktree: publishes its green like a normal one, drops its red without touching the investigation. |
| `verify/postgate_worker/side_gate_tests.rs` | Tests of the tip gate beside a red: gated before the bisect ends, green kept, culprit still reported, at most two slots. |
| `verify/postgate_worker/stall.rs` | **Pure.** Whether a post-merge gate unit was killed by the stall watch: the last non-empty line of its stored tail starts with `stalled: `. A failed gate whose every failed unit stalled is unmeasured, not red. |
| `verify/postgate_worker/watchdog.rs` | The post-merge gate's watchdog: caps the batch idle hold, and tells the owner once per incident when the gate was held or unfinished past the cap, or master stayed red over an hour with no gate in flight. Its `notify_owner` is local because `channels::owner_notice` compiles in the app crate. |
| `verify/probe.rs` | Proofs on the master head. |
| `verify/provision.rs` | Makes the IDE verify box available to a project's IDE worktrees: `reconcile` writes a daemon-owned `.mcp.json` and settings entry when `autopilot_state.ide_verify` is on and removes them when off. Runs only on `POST /projects/{id}/ide-verify`. |
| `verify/queue_api.rs` | The owner's diagnostic view of the verify queue: `POST /verify/queue` lists queued, running and recent units with worktree, command, status and `overdue`, bounded. Owner only; MCP tool `verify_queue`. |
| `verify/read_access.rs` | Who may read a ticket's verdict beyond its owner (a run reads its tree's own gate ticket) and the `seen_at` mark when a finished verdict is handed back to a run. |
| `verify/red_expected.rs` | The RED half of RED/GREEN at the gate: `parse` reads a leaf report's `red_expected` list and `red_on_exactly` says whether a done verify ticket is red on exactly those tests. Not wired to the tree gate yet. |
| `verify/render.rs` | The text of a ticket (`render`, `render_units`): units, note, unclaimed files, verdict. Shared by `verify_cli` and the verdict prompt of `execution/runs/verify_wake.rs`. |
| `verify/resolve.rs` | Resolving the repository state and paths to verify. |
| `verify/runs.rs` | The `verify_runs` table: one row per gate the daemon ran or skipped, with scope, verdict, duration and output tail. Recording is best effort and never changes a verdict; it records gates, never runs or judges one. |
| `verify/scope_gate.rs` | Applying the scoped verification gate. |
| `verify/settle_poll.rs` | One poller per executor for the units `settle` waits on: each tick reads them all in one batched query and answers each waiter (finished, row missing, limit reached). A dropped waiter leaves no entry. |
| `verify/skip_clippy.rs` | `NUCLEOS_GATE_SKIP_CLIPPY` for a test unit whose group's check unit already passed at the same worktree and fingerprint, so clippy is not run twice. Never for post-merge, probe, recheck or bisection runs. |
| `verify/store.rs` | The `verify_requests` (tickets: what was asked and what the planner decided) and `verify_cache` (green units only) tables. Unit state stays in `verify_runs`, read by `run_id`. |
| `verify/supersede.rs` | Ends the still-queued units of a job's or run's older requests when the same caller asks again for the group at a new fingerprint (`superseded`, not a failure). |
| `verify/wake.rs` | The per-ticket done watcher: `post_verify` spawns it for a `Caller::Run` ticket the hold left unfinished; it polls until done, then calls `verify_wake::deliver` once, or `verify_wake::abandon` after its span or when the ticket vanishes. |
| `verify_cli.rs` | `nucleos-core --verify` and `--verify-ticket <id>`: the CLI client of `POST /verify`; sends the cwd as the worktree, follows the ticket through `/verify/status`, prints the units and maps the verdict to an exit code. Never starts a daemon. |
| `voice_router.rs` | The voice router: `LiveState` rebuilt each turn behind `StateFetcher`, the pure `route` (steer, ask, create, correct, ask aloud below a threshold) and the `IntentModel` seam with its Ollama implementation. Decides only. |
| `voice_supervisor.rs` | Voice as supervisor, phase 2: only the `pub mod` lines (router, live state, token, prompt, session, supervisor loop). |
| `voice_supervisor/live_state.rs` | `LiveState { working, focus, recent }`: what the router may know on one turn, rebuilt every turn by the caller from routes the screen already calls and never cached; enforces the 10 rows / 2 ids / 6 turns limits. No I/O. |
| `voice_supervisor/prompt.rs` | The large model's prompt for one ask/create turn: the hot set block, the sentence and live state, the JSON `Plan` it must answer with, the closed `PlannedAction` op list, and `is_confirmation`. No I/O. |
| `voice_supervisor/router.rs` | The pure `route(live_state, sentence, model_output) -> RouteDecision` (steer, ask, create, correct; ids resolved only against `LiveState.working`; degraded focused chat when the model is down), plus `build_prompt` and `output_schema`. No I/O. |
| `voice_supervisor/session.rs` | The `/voice/supervisor/*` handlers: enter (mint the session token, answer only `{session_id}`), leave (revoke), and a turn (ask the small Ollama router, read `voice.yaml`'s threshold, hand both to the supervisor loop). Mounted by `http/voice_supervisor.rs`. |
| `voice_supervisor/supervisor.rs` | The supervisor loop: the one live voice session and its turns, acting only as a loopback HTTP client with the session's Admin bearer: steer posts the sentence to `/runs/{id}/message`; ask/create wake the large model as a read-only `plan` run. |
| `voice_supervisor/supervisor_tests.rs` | Tests of the supervisor loop against a real `create_run_route` and a fake loopback daemon: origin, token lifecycle, degradation spoken once, steer, create after the confirm word, approve named first. |
| `voice_supervisor/token.rs` | The voice session's Admin API token: minted per session (earlier ones revoked first), revoked on leave; the bearer stays in the daemon and its `Debug` is redacted. |
| `waiting/choose.rs` | `POST /waiting/items/{id}/choose`, `.../answer` and `POST /waiting/items/accept-proposals`: the item id's namespace picks the existing write path, so a press here equals the same press on the old screen. |
| `waiting/gate_red.rs` | Rich `gate_red` payload: failure counts and first failure parsed from the gate output (`GateFailure`, `FirstFailure`), and the `gate_red` park payload built from them (counts, first failing test, a choice and links). |
| `waiting/handled.rs` | `GET /waiting/handled?since=` (what the owner settled since, newest first, max 50) and `POST /waiting/items/{id}/reopen` (only `dec:` ids, via `triage_rules::reopen`); reopening only asks the question again. |
| `waiting/item.rs` | The `WaitingItem` contract (`GET /waiting/items` payload, envelope `{v:1, items}`): serde types for items, evidence and choices, plus the invariants fixtures are checked against. |
| `waiting/item_build.rs` | Read-time builders that turn each source row (decision, proposal, vcs, wheel, ...) into a `WaitingItem`. |
| `waiting/items_http.rs` | HTTP routes of the waiting inbox (`GET /waiting/items` is served here; the write routes land in later chunks). |
| `waiting/mod.rs` | Waiting inbox payload: declares the contract (`item`) and every later submodule up front, so later branches only fill their own file. |
| `waiting/payload.rs` | The decision builder: `decision_item`/`decision_item_with` in the stored-payload, template, fallback order, and `apply_payload`, which lays a stored Waiting payload over the fallback item all or nothing (moved out of `item_build.rs`; `build` re-exports the two public functions). |
| `waiting/rich.rs` | Enriches Waiting items at read time: push commits from `git log` and the file diff counts of a fence park from `run_diff`. |
| `waiting/sq_item.rs` | Builder of spec-question (`sq-*`) Waiting items: context, options, section and why-owner into summary, evidence, spec link and choices. |
| `waiting/templates.rs` | Recogniser and payload producer for the path-fence park (`type=paths`: `files` evidence, "Widen paths" / "Revert files" choices, `WIDEN_ANSWER` / `REVERT_ANSWER`); `fence_park_payload` is what `tree_job/driver.rs` parks with. The land-owner merge needs no payload (`build::land_owner_item`). |
| `waiting/vcs_item.rs` | The waiting item of a git queue request (`vcs_item`): the landing awaiting the owner, an exhausted daemon merge into a tree (`Try again` / `Drop branch`, conflict behind a disclosure; `VCS_RETRY_CHOICE`, `VCS_DROP_CHOICE`) and any other escalated request; `build` re-exports it. |
| `wip.rs` | The per-project work-in-progress brake: caps how many proposals may sit unreviewed before autonomy stops starting new work, self-clearing on one human review and failing closed like `budget.rs`. |
| `work_nodes.rs` | The hierarchical-orchestration store (migration 0216): one row per root, orchestrator or leaf node, with depth/width/budget limits, owned-path overlap checks, widen requests, decisions, close summaries and the tree render. |
| `work_nodes/journal.rs` | What a node tells the tree journal, beside the types in `work_nodes`: the wire names a `log` kind is accepted under (`tried`, `failed`, `decided`, `note`, or `tentei`, `falhou`, `decidi`, `nota`) and the early store of the three owner sentences on the node's columns. |
| `work_nodes/paths.rs` | Owned-path glob rules of the node tree: literal-prefix overlap (`globs_overlap`, `sets_overlap`), `normalise_glob`, `path_contained` and the L1 `check_containment`. Pure; never touches the database (`work_nodes.rs`). |
| `work_nodes/tree.rs` | The tree view of a root's nodes: `View`, `Tree`, `TreeNode`, the ordered read (`tree`) and the pure markdown rendering (`render`), brief held to `BRIEF_MAX_CHARS`. Re-exported by `work_nodes.rs`. |
| `workflow_records.rs` | The AI workflow's ledgers kept by the daemon: the `workflow_records` table (metric/rework/intent/event), `POST /workflow/records` behind the `record` MCP tool, and reads joining a task's rework to its verifications. |
| `workflows.rs` | The workflow library, the pin a project keeps and how far the two have drifted apart. A workflow is a bundle (graph, node bodies, contracts, scripts, model assignments); this module parses only a bundle's manifest. |
| `workflows/condition.rs` | The condition language of a workflow's decision nodes: parse (`==`, `!=`, `in [..]`, all-`and` or all-`or`) and evaluate against `Facts`. Pure; an unpublished key is `Eval::Unpublished`, never false. |
| `workflows/consent.rs` | What installing or updating a workflow consents to: every command the bundle's graph would run, verbatim, and which of them differ from what the project runs today. Judges nothing (no allow-list, no "dangerous" pattern); pure, graphs and an overlay in, the listing out. |
| `workflows/editor.rs` | The visual editor's disk and pin half: read a bundle's graph with its bodies and revision, check a draft, and save graph and bodies staged-then-renamed. Refuses paths leaving the folder; only ejected pins are writable. |
| `workflows/effective.rs` | The graph a job actually walks: the bundle's graph with the project's overlay applied, loaded as an `EffectiveGraph`; also `project:` command resolution, disabled causes (shadow vs project), `freeze` and the running-vs-installed report. |
| `workflows/facts.rs` | What a condition is evaluated against: the flat `<node>.<key>` fact map, `job.*`/`project.*` engine facts, and the reader of a node's `.nucleos/<id>.json` emission. Pure parse plus a thin reader. |
| `workflows/graph.rs` | What a workflow's graph is, and what a project changed about it. A module of its own precisely so the property `workflows.rs` claims stays true: install, eject and drift do not know what a node is, and never will. |
| `workflows/hooks.rs` | The hooks a bundle's manifest declares, validated at packaging and run by the daemon from the library copy: `POST /hooks/bundle`, called by `ask_daemon.py` for `Stop`, `SubagentStop` and `UserPromptSubmit`. First exit 2 blocks; fail-open elsewhere. |
| `workflows/materialize.rs` | Puts a pinned bundle's `owns:` files into a checkout (install/update, `POST /workflows/sync`, job and run worktrees) and unmaterializes on unpin. Never over an edit: each file is recorded with its hash and a changed one is a reported conflict. |
| `workflows/package.rs` | `--workflow-package <name> <version> --source <dir>` packages a bundle source as materialized, and the older `--from <project> --manifest` copies a manifest's `owns:` paths into the library as a new version with a local git commit. No daemon, no network. |
| `workflows/param_file.rs` | Reads and rewrites ONE scalar of a bundle's YAML state file by dotted key with a line scan, leaving comments, layout and line endings byte-identical. Refuses block, flow, anchored or tagged values, duplicate keys and multi-document files. Pure. |
| `workflows/param_manifest.rs` | The tunable parameters a bundle declares (`params:`: name, type, bounds, tier, file and key): parsed late, validated at packaging, with `ParamDecl::check`. Read from the library copy only. |
| `workflows/param_service.rs` | The single entry point for changing a declared parameter (`set_value`, `rollback`, `state`, `history`, `set_mode`): applies manifest, bounds, tier and auto/fixed, records baseline and hand edits, and edits the file's scalar in one transaction. |
| `workflows/param_store.rs` | The append-only per-parameter value history (`workflow_param_history`) and the auto/fixed mode (`workflow_param_modes`). `append` and `set_mode_on` run on the caller's transaction and leave a feed line without the value. |
| `workflows/store_tests/commands.rs` | Test-only: `project:gate` resolution, install/update command listing and diff, overlay neutralising a command. |
| `workflows/store_tests/mod.rs` | Test-only: mounts the bundle store contract tests and their shared fixtures. |
| `workflows/store_tests/publish.rs` | Test-only: publishing is append-only, bad names refused, version ordering. |
| `workflows/store_tests/rows13.rs` | Test-only: disabled by shadow vs project; newer exists vs drifted vs ejected. |
| `workflows/store_tests/seeding.rs` | Test-only: the autopilot seeded on first start, re-seeded when missing or hash-mismatched. |
| `workflows/store_tests/snapshots.rs` | Test-only: a frozen graph with its bundle hash, and the running-vs-installed report. |
| `workflows/timeout.rs` | How long a node may run: the node's own timeout, the workflow's default and the engine's ceiling, resolved to one effective value. |
| `workflows/walk.rs` | The pure graph walker: a graph, the state of its nodes and the published facts in, the next `Step` out (run a node, fan out, merge, settle a revert, replan, wait, halt, stuck or finish). No database, worktree or subprocess. |
| `write_pool.rs` | The write queue of the verify executor and the quota history: one connection of its own (`storage::open_background`) that `main` installs and `for_writes` hands out, so their writes no longer hold connections of the pool the runs and trees read through; without it (tests) the given pool is answered. |

## Scripts and migrations

Files outside the Rust tree. The module map check does not count these rows.

| File | Role |
|---|---|
| `core/migrations/0422_decision_events.sql` | Tables `decision_events` (the append-only log, `seq` autoincrement) and `decision_event_cursors` (the detector's watermark and named subscribers). |
| `scripts/decision_watch.py` | Follows `GET /api/decisions/events` for a Monitor, one JSON line per event: SSE, or long-poll with `--long-poll` or as fallback; resumes by `seq` after a drop; filters `--since`, `--owner-only`, `--kind`; `--once`. |
