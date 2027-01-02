---
title: Configuration
description: Reference for NucleOS settings, covering the System screens, machine documents, engine opt-in, accounts, budgets, appearance and per-project documents.
---

NucleOS keeps its settings as named documents. Each document has a schema that the daemon serves, and the
app draws its form from that schema, so a field's name, default and description on screen match the
reference below. There are two kinds.

- **Machine documents** belong to this computer: pillars, models, verification and so on. They are edited
  under System, Machine, or for Email, Voice and Calendar under System, Channels.
- **Project documents** belong to one project: autopilot rules, automations, engine choices and the like.
  Each is edited on the screen that owns it.

A document that was never written reads as its defaults. Defaults are listed below; a blank cell means the
field is unset.

## The System screen

System has nine tabs.

| Tab | What it holds |
|---|---|
| Health | Subsystem readout, sidecars with their last output and failure, and the router report |
| Limits | Spend and project brakes, budgets, per-run costs and the quota brake |
| Backups | Space used by the database, backups, files and logs; compaction; staging a restore |
| Access | API tokens, minted with a name and a level, and remote devices |
| Linked machines | Which central this machine is linked to, or the machines linked to it |
| Channels | Telegram, Email, Voice and Calendar, with pairing, identities and the primary channel |
| Notifications | Which kinds of feed event are silenced, and desktop notifications |
| Accounts | Engine accounts and the default account |
| Machine | Brain, Engines, Daemon, Appearance, Quota notch and the machine documents |

## Linked machines tab

Several machines can work on the same projects through one of them, the central.

1. On the machine that stays on, press **Set as central** and turn remote access on if it is off.
2. Type a name for the other machine and press **Create code**. The code works once, for five minutes.
3. On the other machine, open this tab, enter the central's address and the code, and press **Join**.

**Remove** on the central ends that machine's access, and **Stop being the central** ends it for all of
them. **Leave** on a linked machine forgets the central and keeps what was already copied; the central goes
on listing the machine until it is removed there. A machine the central no longer accepts says so here and
can join again with a new code.

## Machine tab

### Daemon

Two controls: start the app with the system (autostart), and restart the daemon. Changes to the Email,
Voice and Calendar documents wait for a restart.

### Brain

| Control | What it does |
|---|---|
| Distiller model | The model the knowledge distiller uses on its next pass. A choice this machine cannot serve leaves the queue waiting instead of falling back to the cloud |
| Answer window (days) | How long a captured question waits for an answer |
| Digest hour | When the knowledge digest is produced |
| Ingest: Conversations, Calendar | Whether those sources feed the knowledge store |
| Past conversations | Sends up to 40 exchanges per chat to the distiller model, a few chats a day, for the project you pick |
| Embedding model | An Ollama model that is already pulled. Applied at once; rows embedded by the previous model are re-embedded in the background |

The embedding model is a `models` setting, `embedding_model`, default `qwen3-embedding:0.6b`. Embeddings are
always local.

### Engines and engine opt-in

The Engines panel carries one switch per optional CLI engine; today that is the Antigravity CLI (agy).
Turning it on shows the daemon's warning first (it says Google does not support running agy this way on
consumer plans and that the account may be suspended), and the switch only changes after you press
**Enable**. Turning it off needs no dialog. The `agy` document has two fields.

| Field | Default | Meaning |
|---|---|---|
| `enabled` | false | Whether the agy engine may be used at all |
| `acknowledged_warning_version` | unset | The warning version you accepted. Raising the warning's version revokes the acknowledgement |

agy is refused for agents, teams and council. The panel notes when the binary was not found on the machine.

Which engine does what is chosen per project in the `engine_choice` document. It maps roles to a choice:
`all` for any role without its own, `root`, `orchestrator` and `leaf` for tree nodes, and `phases` for named
phases (plan, execute, review, rescue, maintenance, bootstrap, red, green, refactor).

### Machine identity and role

The `machine` document has a `name` (when unset, the system hostname) and a `role` of `primary` (default)
or `secondary`. The primary owns machine-wide channel and routine supervision.

### Models and prices

The `models` document routes work to models and holds the provider keys' settings.

| Key | Default | Meaning |
|---|---|---|
| `claude_model`, `codex_model` | | Model used by that runner |
| `primary_runner` | | Which agent CLI answers a run; an unknown value keeps Claude |
| `plan_model`, `review_model`, `resolve_model` | | Where a job's plan, review and the queue's conflict resolution run; unset `resolve_model` keeps `claude_model`, unset plan and review take the floor below |
| `critical_floor_model` | `opus` | Lowest model for plan and review steps: used when their own key is unset and `claude_model` is below it, and the router cannot go under it. An explicit `plan_model`, `review_model` or pin still wins |
| `resolve_effort` | | Reasoning effort for conflict resolution; unset leaves the CLI default |
| `utility_model` | | Cheap model for background one-shots; unset picks the runner's default |
| `voice_cleanup_model` | | Model for voice cleanup; unset leaves transcripts raw |
| `embedding_model` | `qwen3-embedding:0.6b` | Local embedding model |
| `local_engine` | | `ollama` or `openai_compatible` (llama.cpp, LM Studio, vLLM) |
| `local_base_url` | | Where that server listens; loopback only |
| `local_context_tokens` | | Context window the local server serves, which you declare |
| `local_assistant_model` | | Moves Telegram chat turns onto a local model |
| `local_triage_model` | | Keeps email triage on this machine |
| `hosted_assistant_model` | | Model for a hosted chat turn over OpenRouter |
| `assistant_choices` | built-in list | Models a conversation may be moved to, in the order the window offers them |

Credentials for this area are stored apart from the document: `openrouter-api-key` (without it a hosted
turn is refused before any request leaves the machine), and the optional `anthropic-api-key` and
`openai-api-key`, used only to list the newest models in the chat picker. A key for the autopilot judge is
stored the same way. The Anthropic and OpenAI keys take effect after a restart.

**Price refresh.** `model_prices` holds vendor prices in USD per million tokens, keyed by normalised model
id, and `prices_as_of` records when the vendors' pages were last read. Both are written by the daemon, never
by hand. `auto_refresh_prices` (default true) lets the daemon refresh them when they go stale and when the
devtime page meets a model with no price. The analytics devtime section has a refresh-prices button that runs
regardless of that switch.

### Loadout preview (briefing)

On an agent's detail page, the **Briefing** section previews what that agent would receive at spawn for a
sample task. Type a task, pick **Runs in** (Team or Job node) and read the result: the memory block, the
effective tools with where each came from (box base, approved for the agent, approved for the team) and the
context files with their state. It is read-only: the daemon resolves it the way a spawn does and records
nothing.

### Appearance

The theme is System (follows the operating system), Light or Dark, saved on the click. It is kept in this
browser or window, not on the daemon, and does not follow you to another machine.

### Quota notch

One switch per subscription the quota sidecar reports, deciding whether the notch at the top of the window
draws it. It is also a preference of the app only, and does not affect the quota brake. A subscription never
signed in on this machine is not listed.

## Limits tab

### Budget

| Field | Meaning |
|---|---|
| Window limit | Spending ceiling for the budget period; blank means no ceiling |
| Hourly limit | Spending ceiling per hour; blank means no ceiling |
| Period | `daily`, `weekly` or `monthly` |
| Per-run reserve | Amount held back for each run |
| Time cost per hour | Cost assigned to an hour of time |
| Relay chain limit | What one chain of conversations handing work to each other may spend |

Press **Save budget** to apply. Above these, the Spend and brakes row counts projects, those running and
those braked. A project brake holds what that project would start, and stops nothing already running.

### Quota brake

Switch **Enable quota brake**, then set **Pause above 5h usage** and **Pause above 7d usage** as percentages.
When the provider's usage passes either level, new autonomous work waits until the window resets. Only that
provider's windows count.

## Accounts tab

Accounts are sign-ins to engine CLIs, grouped by engine, each with its 5-hour and 7-day usage, time to reset,
live sessions and state.

- **Add account** asks for an engine and a label, then runs the sign-in: finish it in your browser, and paste
  the code if one is shown. Claude also accepts a pasted token.
- The card menu offers **Rename**, **Redo login** (or **Replace token**), **Log out**, **Pause** or
  **Resume**, and **Remove**.
- **Default account** is used when a chat's account chip is on Auto. Choose Auto, any account of an engine,
  or one account.

## Machine documents

These documents are listed on the Machine tab under their names. Only those not covered above are listed.

| Document | Key | Default | Meaning |
|---|---|---|---|
| `verify` | `capacity` | 4 | Weight units that may run at once on the machine |
| | `max_concurrent_units` | 3 | Verify and gate units at once, whatever their weight |
| | `unit_timeout_seconds` | 1800 | Wall clock before a unit is killed |
| | stall_window_seconds | 0 | A unit with no CPU and no output this long is killed and failed; 0 derives it from earlier runs |
| | `cache_days` | 7 | Days a green unit stays reusable |
| | `disk_cap_gb` | 60 | Ceiling on the machine's warm verification state |
| | `aging_seconds` | 1800 | Wait before a queued request moves up one priority level |
| | `broker_prefix` | `[]` | Argv prefixed to every unit |
| `git` | `squash_checkpoints` | true | Collapses a leaf's checkpoint and autoformat commits into one when merged |
| `keep_awake` | `keep_awake_while_working` | true | Holds off idle sleep while a run is live; closing the lid still obeys the system |
| `background` | `background_silence_hours` | 24 | Silence after which a chat's background task stops being kept alive |
| `central` | `clone_parent_dir` | empty | Folder for newly cloned projects, absolute; empty means NucleOS/Projects under home |
| `github` | `enabled` | true | The GitHub pillar's switch |
| | `autonomous_reads` | `[]` | `gh` prefixes a run may execute without asking, within a built-in ceiling |
| | `autonomous_actions` | `[]` | Actions the daemon executes without asking, within a built-in ceiling |
| `calendar` | `default_tz` | empty | IANA zone; empty asks the operating system |
| | `working_hours_start`, `working_hours_end` | `09:00`, `18:00` | Where a proposal may land; not when you are busy |
| | `working_weekdays` | mon to fri | Lowercase three-letter day names |
| | `propose_time_for_actions` | false | Whether an action-class message may file a proposal asking for time |
| `router` | `mode` | `off` | `off`, `shadow` or `apply` |
| | `url` | `http://127.0.0.1:8080` | Router address |
| | `timeout_ms` | 2500 | Request timeout |
| | `surfaces` | `{}` | Surface (runs, team, council, recruit, agents) to mode |
| `council` | `rounds` | 1 | Deliberation rounds |
| | `timeout_seconds` | 600 | Per-council timeout |
| | `members`, `chairman` | | The roster; with none, there is no council |
| | `consumers` | both false | Whether `job_review` and `proposal_advice` get the council's opinion |
| `devtime` | `enabled` | true | Transcript ingestion |
| | `cycle_seconds` | 60 | Seconds between ingestion cycles |
| | `idle_minutes` | 15 | Silence after which a session counts as idle |
| | `retention_days` | 180 | Older sessions are deleted; 0 keeps them |
| | `projects_dir` | empty | Transcript folder; empty means the Claude projects folder under home |

### Voice

Voice is edited under System, Channels. It is off by default because it opens a microphone.

| Key | Default |
|---|---|
| `enabled` | false |
| `hotkey` | `Ctrl+Alt+Space` |
| `memo_hotkey` | `Ctrl+Alt+M` |
| `conversation_hotkey` | `Ctrl+Alt+C` |
| `capture_hotkey` | `Ctrl+Alt+N` |
| `retain_dictations_days` | 7 |
| `stt_url`, `stt_command` | empty |
| `tts_url`, `tts_command` | empty |

A resident transcriber or speaker on loopback (`stt_url`, `tts_url`) is preferred over the command form when
both are set. The command form appends the audio path last for transcription, and for speech it takes text
on standard input and returns a WAV on standard output. `hints` lists terms said often and heard badly.
`capture_hotkey` opens the Brain capture box. `transcribe_cmd` is accepted as another name for `stt_command`;
setting both is an error. Voice messages from the messaging channels use the same transcriber.

## Project documents

| Document | Notable keys |
|---|---|
| `autopilot` | `max_turns`, `gate_before_publish` (false), `gate_after_land` (false), `revert_on_red` (false), `scoped_final_gate` (false), `release_branch`, `judge`, `verify_guard` (`observe` or `refuse`), `verify_disk_cap_gb`, `postgate_min_interval_mins` (0), `schedules`, `repo_triggers` |
| `automations` | `rules`: preset rules, both switched off |
| `browser_project` | `local_origins` |
| `engine_choice` | `all`, `root`, `orchestrator`, `leaf`, `phases` |
| `workflow_pins` | `workflows` |

`attention_brake` in `autopilot`, when unset, means the brake is on: a job asks whether you are at the
keyboard before it starts its next node. `health_breach_intent` (false) writes a breached health readout as
a new intent record. See [Autopilot](autopilot.md) for how these behave and [Projects](projects.md) for
where each project's documents are edited.

## Resetting and history

Each document keeps versions, and the form offers its history. A settings reset or rollback from the command
line edits the database, so stop the daemon first.
