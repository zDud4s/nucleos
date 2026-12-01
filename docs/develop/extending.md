---
title: Extending NucleOS
description: How to add an agent, a workflow skill, a daemon MCP tool or a sidecar to NucleOS.
---

NucleOS has four extension points. Each one lives in a fixed place in the repository and is
embedded or discovered by the daemon, so a new piece never needs a change to the shell. Read
[Architecture](architecture.md) first for the process layout, and [CONTRIBUTING.md](../../CONTRIBUTING.md)
for the gates a change must pass. For how a node uses these pieces in a run, see
[Lifecycle](lifecycle.md).

| To add | Where it goes |
|---|---|
| An agent | `core/assets/agents/<name>/<version>/` |
| A workflow skill | `core/assets/nucleos-dev/.claude/skills/<skill>/` |
| A daemon MCP tool | `core/src/mcp_tools/` |
| A sidecar | `sidecars/<name>/`, one Go module |

## Agents

An agent is a package: a directory named `<name>/<version>/` under `core/assets/agents`. The
built-in ones are `coder`, `researcher` and `reviewer`, and the reviewer carries several versions
side by side (`1.0.0` to `1.0.3`).

### Package layout

A package holds:

- `agent.md`, a YAML frontmatter block followed by the prompt body;
- `output.md`, the shape of what the agent hands back;
- the knowledge files the frontmatter names.

See `core/assets/agents/coder/1.0.0/agent.md` for a complete example, and
`core/assets/agents/coder/1.0.0/output.md` for an output spec.

The daemon reads a package strictly. It refuses an unknown frontmatter key, an unknown capability or
context source, a name or version that disagrees with the frontmatter or with the directory it sits
in, a knowledge path that is absolute or leaves the package, an `inject` file that is missing, and a
missing `output.md`. A package that parses is one the launcher can use without checking again. The
name must be lowercase letters, digits and `-`, starting with a letter, and the version must be
strictly `X.Y.Z`.

### Frontmatter

```yaml
---
name: reviewer
version: 1.0.3
description: Reviews a diff or document and returns findings with severity and location.
capabilities: [fs.read]
context: [project.instructions, project.memory, project.decisions]
knowledge:
  inject: [knowledge/checklist.md]
  on_demand: [knowledge/patterns/*.md]
---
```

| Key | Meaning |
|---|---|
| `name`, `version` | Must match the directory. An agent is addressed as `name@X.Y.Z`; a reference without a version is refused rather than resolved to the highest one. |
| `description` | One line; what is shown when something has to choose this agent. |
| `capabilities` | The tools the agent is given, from the closed list below. |
| `context` | Project material put into the prompt, such as `project.instructions`, `project.memory` and `project.decisions`. |
| `knowledge.inject` | Files always placed in the prompt. |
| `knowledge.on_demand` | Globs of files the agent reads when it needs them. |

`knowledge.on_demand` needs the agent to be able to read files, so a package that sets it must
also have the `fs.read` capability.

### Capabilities and toolsets

The capability vocabulary is closed. These are the six values, taken from the code that parses them:

| Capability | Grants |
|---|---|
| `fs.read` | Reading files. |
| `fs.write` | Writing files. |
| `shell` | A shell. |
| `web` | Web search and reading. |
| `memory.read` | Reading project memory. |
| `mcp.nucleos` | The daemon's own MCP tools. |

The runner's tool policy is derived from the list and never stored. An empty list gives `none`. A
list with only `memory.read` and `mcp.nucleos` gives `mcp_only`. Any of `fs.read`, `fs.write`, `shell`
or `web` gives `unrestricted`. The agent is then handed the concrete tools of the engine it runs on, and
a capability an engine cannot honour is refused rather than ignored. For Codex the capabilities are a
write ceiling, not an exact list, because its sandbox is coarse: read-only blocks writes, while
workspace-write grants writing and the shell together. The local model supports only `memory.read`
and `mcp.nucleos`.

The three built-ins show the range. The reviewer has only `fs.read`. The researcher has `fs.read`,
`web` and `memory.read`. The coder has `fs.read`, `fs.write` and `shell`, and its prompt tells it to use
the shell for inspection only and to hand back test commands instead of running them.

### Versions are immutable

The daemon embeds the packages at build time and installs them under the machine's `agents` home at
startup. A version directory is immutable once installed: the same `name@version` with different content
is an error, not an overwrite. To change an agent, add a new version directory (as the reviewer did) and
leave the old one in place. A package that cannot install is reported in the log and is unavailable; the
other packages still install.

## Skills and the workflow bundle

The workflow that drives a project's phases is a bundle called `nucleos-dev`, whose source is
`core/assets/nucleos-dev`. Its manifest is `core/assets/nucleos-dev/bundle.yaml`, and its header
comment documents the layout.

### Layout of the bundle

| In the bundle | In a project | Role |
|---|---|---|
| the workflow docs folder | same path | Workflow docs, speed table, prompt contract and packet schemas. |
| `.claude/skills/<skill>/` | same path | The phase skills for Claude Code. |
| `.claude/agents/wf-*.md` | same path | The phase cockpits. |
| `.agents/skills/<skill>/` | same path | The Codex mirror, generated from the bundle's Claude skills when the bundle is packaged. |
| `agents-block.md` | a managed block in `AGENTS.md` | The workflow's entry point. |
| `scripts/` | never materialized | The gate and engine scripts, run from the bundle's library directory. |

The bundle mirrors the project, so a file's path inside the bundle is the path it gets in the project.
Skills in the bundle include `orchestrate`, `orchestrate-tdd`, `planner`, `executor`, `reviewer`,
`rescue`, `maintenance` and `skill-authoring`; the list is the `owns:` section of the manifest.

### Adding or editing a skill

Read the skill `core/assets/nucleos-dev/.claude/skills/skill-authoring/SKILL.md` before you touch
any `SKILL.md`. It sets the rules, and the main ones are:

- A new or edited skill needs a recorded baseline failure. Run a realistic scenario through a subagent
  without the skill, keep the excerpt that shows the failure, then repeat with the skill and keep the
  corrected excerpt. A summary such as "failed before" does not count.
- The frontmatter `description` states only when the skill should load. Procedure, commands and ordering
  go in the body, because a description that narrates steps gets followed instead of the body.
- Do not declare `tools:` in a skill's frontmatter. That field is inert for skills and belongs to agent
  files. The tool wall of a phase lives in its `wf-<phase>.md` cockpit.
- Quote a `description` that contains a colon, or the frontmatter does not parse and the description is
  silently lost.
- List the skill in `bundle.yaml`. A skill the manifest does not list is silently absent from the
  Codex mirror. Never edit the mirror by hand, and never edit a materialized copy in a project: the
  bundle is the source.

### Manifest sections

`bundle.yaml` has three parts that matter when extending:

- `owns:` is the set of project paths the workflow claims. A row without a trailing `/` claims one file;
  a row ending in `/` claims everything under that directory. It is also the list of what gets
  materialized.
- `hooks:` is what the daemon wires into the project's Claude Code settings. Each entry names an
  `event`, an optional tool `matcher`, a `script` relative to the bundle version directory, its `args` and a
  `timeout_secs` from 1 to 50.
- `params:` declares tunable parameters. Each has a `name`, a `type` (`int`, `float`, `bool` or `enum`),
  bounds, a `default`, a `tier` (1 lets the tuner change it, 2 and 3 are owner only), and the
  `file` and `key` where its value lives.

## How the daemon materializes the workflow

The daemon puts the bundle's `owns:` files where agents read them, and never over a file someone
edited. It records the hash of every file it writes, per project and per worktree. On each run, every
provided file falls into one case:

- **Missing**: written.
- **Identical to the bundle's**: left alone, and adopted into the record if it was not there.
- **Unchanged since the daemon wrote it**: overwritten with the new version.
- **Edited**: never overwritten. It is reported as a conflict with both hashes and the path of the
  bundle's copy, which is enough to show a diff.
- **Present but never recorded**: also a conflict, because nothing says whose it is.

A file the previous version provided and the new one does not is deleted when untouched, and kept and
reported when edited. If the record itself does not parse, the whole run stops and writes nothing.

Two exclusions are fixed. The classifier hook files under `.claude/` (the settings file and the hooks
directory) are skipped whatever a manifest says, because a bundle that provided them would unwire the
gate every tool call passes through. And `AGENTS.md` is the project's file: a manifest may name one bundle
file as `agents_block:`, and only the region between its marker lines is replaced, prepended or created,
leaving everything outside untouched.

Worktrees get the workflow as they are made. A worktree you create by hand with `git worktree add`
calls the daemon through the `post-checkout` hook that `scripts/install-hooks.sh` installs, which runs
the sync for that tree. You can run the same sync yourself against a running daemon:

```sh
nucleos-core --workflow-sync <worktree>
```

When more than one project matches the repository, add `--project <id>` to choose. A missing or
refusing daemon is a line on stderr and never a failed `git worktree add`; run the command again once
the daemon is up.

## Adding an MCP tool to the daemon

The daemon's MCP server is built on the `rmcp` crate and lives in `core/src/mcp_tools`. Every tool is
an async method on `NucleosTools`, marked `#[tool(description = "...")]`, inside an impl block that
carries `#[tool_router(router = ..., vis = "pub(super)")]`. The files group them:

- `core/src/mcp_tools/tools.rs`: work, knowledge and the team (projects, runs and jobs, email, web, chats).
- `core/src/mcp_tools/ops_tools.rs`: operations tools.
- `core/src/mcp_tools/task_tools.rs`: task tools.
- `core/src/mcp_tools/context_tools.rs`: context tools.

`tool_router()` in `core/src/mcp_tools/server.rs` adds the four routers together. They are split only
to keep each file under the size ceiling. A new tool therefore goes into the impl block whose theme it
fits, with parameters as a struct deriving the schema types (the existing ones sit in
`core/src/mcp_tools/params.rs`). The method returns a `String`, usually through `json_result` or
`error_json`, and calls the daemon through `self.client`.

Adding the method is not enough. Three more places decide who may call it:

1. **The effects table.** `TOOL_EFFECTS` in `core/src/mcp_tools/effects.rs` classifies every tool as
   a `ToolEffect`: reads of the daemon's own state, writes of its own state, reads of untrusted
   content, or `Acts`. A name missing from the table resolves to `Acts`, which is the safe default. The
   test `every_registered_tool_is_classified` fails when the table and the server disagree, so add a row
   in alphabetical position with a comment when the choice is not obvious.
2. **The boxes.** `core/src/mcp_tools/boxes.rs` holds the tool lists that decide which kind of caller
   is offered which tool: `LOCAL_TOOLS`, `TEAM_TOOLS`, `WORKTREE_BOX_TOOLS` and others. An
   interactive session, a team agent, a job node and a hosted model each get their own list, and
   `McpBox` in `core/src/mcp_tools/server.rs` names them. `McpBox::All` means everything except the
   named job-node tools, so a new tool is served there by default but must be added to any narrower
   box that should see it. The tests in `core/src/mcp_tools.rs` hold the boxes apart, for example that a
   job node is never offered `create_run`.
3. **The daemon route.** A tool usually asks the daemon over HTTP through `DaemonClient` in
   `core/src/daemon_client.rs`, so the endpoint it needs has to exist there too.

A third-party hosted model is only ever offered an explicit allowlist, `HOSTED_TOOLS`, and never an
`Acts` tool. That allowlist is not derived from the table, so a new read-only tool does not reach hosted
models unless you add it deliberately.

## Adding a sidecar

A sidecar is its own process and its own Go module under `sidecars/`, supervised by the daemon.
Sidecars never open the database; they talk to the daemon over HTTP on localhost.

### Start from echo

`sidecars/echo` is the smallest one. Its `main.go` builds an HTTP mux with a health handler, starts
`watchLifeline` and listens on a fixed loopback port. Copy that shape:

- A `go.mod` of its own, with a pinned `toolchain` line.
- `main.go` with a loopback listener (`127.0.0.1` and a fixed port) and a health route.
- `lifeline.go`, copied unchanged. The daemon sets `NUCLEOS_LIFELINE` and holds the write end of the
  sidecar's stdin; when the daemon dies in any way, the read returns and `watchLifeline` ends the
  process so it never sits on its port orphaned. Each sidecar carries its own copy of this file, and the
  copies must stay identical.

### Channel adapters

A sidecar that bridges a messaging platform should not start from echo. The shared library
`sidecars/lib/channelkit` provides the contract and the runner. The platform side is the `Adapter`
interface in `sidecars/lib/channelkit/kit/adapter.go`: it declares its capabilities, executes one
action and returns the platform references of the messages it produced, and shows a typing
indicator on a best effort basis. Failures are classified as retryable or permanent. The wire types are in
`sidecars/lib/channelkit/contract`, and `sidecars/telegram` is a complete adapter to read.

### Wire it into the daemon

1. Add a name constant to `core/src/sidecar.rs` next to `ECHO`, `TELEGRAM` and the others, and a fixed
   address constant if it listens.
2. Start it from the daemon's startup in `core/src/main.rs` with `sidecar::supervise`, giving it the
   name, `sidecar::binary(name)` and the environment it needs. Follow how `ECHO` and `QUOTA` are started
   there. Sidecars start only on the primary instance, so two daemons never fight for one port or one
   account.
3. Build it. `scripts/build-sidecars.sh` discovers every `sidecars/*/go.mod`, compiles each module into
   the daemon's directory as `nucleos-<name>`, and the daemon resolves the binary there, or in
   `NUCLEOS_SIDECAR_DIR` when set.
4. Add a health row if it should show in the readout; the daemon reports each sidecar's liveness from
   the supervisor.

The supervisor restarts a sidecar that exits, waits out a backoff, and publishes its state. That state
is what the System page's Sidecars panel and [Troubleshooting](../use/troubleshooting.md) describe.
