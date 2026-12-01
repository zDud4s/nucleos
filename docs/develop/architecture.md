---
title: Architecture
description: How the daemon, the sidecars and the shell start, talk to each other and keep their data.
---

NucleOS is three kinds of process on one machine, all talking over loopback. The Rust daemon in
`core/` owns every decision and all state. Go sidecars in `sidecars/` each wrap one outside
integration. The Tauri/React shell in `shell/` is a client of the daemon and holds no business
logic of its own. This page is the map; [Lifecycle](lifecycle.md) follows a unit of work through it
and [Extending](extending.md) covers adding to it.

## The processes

```
                          +----------------------------+
                          |  shell (Tauri + React)     |
                          |  reads the token from the  |
                          |  OS credential store       |
                          +-------------+--------------+
                                        | HTTP, bearer token
                                        v
  +-------------------+     +----------------------------+     +-----------------+
  | agent CLI (claude,|<--->|  daemon (core/, Rust)      |<--->|  SQLite         |
  | codex, ...) in a  | run |  axum router, run engine,  |     |  nucleos.db     |
  | git worktree      |     |  vcs queue, verify queue,  |     +-----------------+
  +---------+---------+     |  tree driver, supervisors  |
            |               +------+--------------+------+
            | stdio MCP            |              ^
            v                      | spawn,       | HTTP, service
  +-------------------+            | stdin        | token
  | nucleos-core      |            | lifeline     |
  | --mcp-tools       |            v              |
  | (tool server)     |     +----------------------------+
  +---------+---------+     |  sidecars (sidecars/, Go)  |
            |               |  echo, telegram, email,    |
            +-- HTTP -----> |  web, browser, quota,      |
              to daemon     |  remote                    |
                            +----------------------------+
```

### The daemon

The daemon is the `nucleos-core` executable, built by the `nucleos-daemon` package in
`core/crates/nucleos-daemon`. Its entry point is `core/src/main.rs`, which is startup
orchestration only. In order it:

1. sets up logging;
2. exits with code 20 if something already answers on its port, then takes an exclusive lock on the
   data directory (a second daemon over the same directory is refused with the same code), and on the
   primary instance registers the autostart entry;
3. opens the database and runs migrations;
4. reconciles whatever the last process left half done: runs still marked `running` become
   `interrupted`, approvals whose proposal is gone are resolved, orphaned worktrees are swept;
5. loads or mints the daemon token and builds the model and engine configuration;
6. assembles `AppState` (`core/src/state.rs`), the one place a new cross-cutting dependency is
   added;
7. builds the HTTP router, starts the sidecar supervisors and the background loops (scheduler,
   repository poller, worktree garbage collector, devtime ingestion), then serves.

On Windows the logon task does not run the daemon directly. It runs `nucleos-core --supervise`
(`core/src/supervisor.rs`), a thin loop that starts the daemon, sets `NUCLEOS_SUPERVISED` on it,
and restarts it after a real failure but not after a deliberate stop. Exit code 21 means a restart
was requested; the supervisor swaps a staged `nucleos-core.next` over the executable before the next
launch. Outside the supervisor the daemon relaunches itself with a detached helper. The decisions
live in `core/crates/nucleos-base/src/supervise.rs` and are pure.

A second instance can run beside the first by setting `NUCLEOS_PORT` and `NUCLEOS_DATA_DIR`. It
binds its own port, keeps its own database and registers no autostart and no sidecars.

### The sidecars

Each sidecar is a separate Go module (`echo`, `telegram`, `email`, `web`, `browser`, `quota`,
`remote`) that the daemon supervises through `core/src/sidecar.rs`. The protocol is small:

- **Transport.** A sidecar is a local HTTP server bound to `127.0.0.1`. The daemon listens on port
  8791 unless `NUCLEOS_PORT` says otherwise; the sidecars take fixed neighbours (echo 8792, email
  8793, web 8794, browser 8795, quota 8796, remote 8797).
- **Environment.** The daemon passes each sidecar its configuration as environment variables,
  including the daemon URL and a token. The control token is not handed to them: the email and
  remote sidecars get service tokens minted for them (`mint_service_token`), and the web, browser
  and quota sidecars get freshly minted secrets of their own.
- **Lifeline.** The daemon pipes the sidecar's stdin from itself and sets `NUCLEOS_LIFELINE`. When
  the daemon dies by any route, the kernel closes the pipe, the sidecar reads end of file and shuts
  itself down. A sidecar started by hand does not set the variable and ignores stdin.
- **Restarts.** A supervisor restarts a dead sidecar with a delay that starts at 2 seconds, doubles
  while the process keeps dying young, and is capped at 60 seconds. A sidecar that stayed up for a
  minute counts as having started properly and resets the delay.
- **Visibility.** The supervisor records what it last saw of each child in a process-wide registry.
  The sidecar list route and the readiness rows in `core/src/health.rs` both read it.
- **Location.** `NUCLEOS_SIDECAR_DIR` overrides where the daemon looks for the binaries.

Which sidecars start depends on the machine's configured role: the channel sidecar and the
scheduled routines belong to the primary machine only (`core/src/startup.rs`).

### The shell

The shell is a Tauri window around a React app. It reaches the daemon through the transport in
`shell/src/data/transport.ts`, which holds the daemon URL on loopback and attaches a bearer token. The
token comes from the Tauri command `get_daemon_token` in `shell/src-tauri/src/lib.rs`, which reads
the same OS credential store entry the daemon wrote (service `nucleos`, key `daemon-token`). There
is no token file to find. The page-level helpers in `shell/src/data/client.ts` turn failures into
two typed values: `ApiUnavailable` when the daemon is not there or the token cannot be read, and
`ApiRefusal` when the daemon answered no, with a stable `code` a page can switch on. If the daemon
rotated its token, the transport drops the cached one and asks again.

## How the processes talk

### HTTP API and the token

The daemon's whole surface is HTTP on loopback. `core/src/http.rs` is the only module that knows the
transport is HTTP: it merges the route families that live under `core/src/http/` and applies the
`require_token` middleware once, to all of them. Handlers stay thin; the rules live in the domain
modules they call.

The daemon token is minted on the first start and stored in the OS credential store, not on disk.
`nucleos-core --print-token` prints it for the offline tools that need it. Secrets the daemon mints
for other parties carry a recognisable prefix (`nos_<kind>_...`) so the log redactor can find a
leaked one anywhere.

Authorization is default-deny. `core/src/auth.rs` holds fixed scope tables: a route listed for a
caller's kind is open to it, and a route in no table is owner-only, reachable with the control
token. A run's key opens only the routes a run needs, a council seat and a team run have narrower
tables (`core/src/auth/scoped_routes.rs`), and a remote device passes through the extra gates in
`core/src/auth/remote.rs` and `core/src/auth/grave.rs`.

### Hooks

Agent CLIs run with hook scripts (`core/hooks/ask_daemon.py` and its siblings) that call back to the
daemon before and after a tool call. `core/src/hooks.rs` and its children classify the call, record
it, and can pause a run for approval. The run is identified by its key, never by the request body.

### MCP tools

`nucleos-core --mcp-tools` starts a stdio MCP server (`core/src/mcp_tools.rs`) that the agent CLI
launches as a child. It exposes daemon operations as tools: runs, proposals, the git queue
(`vcs_request`, `vcs_ticket`), verification (`verify`, `verify_status`), work nodes and tree
verbs. It never touches the database. Every tool is an HTTP call made through the typed client in
`core/src/daemon_client.rs`, which takes the address from `NUCLEOS_DAEMON_URL` and the credential
from `NUCLEOS_DAEMON_TOKEN`, or from the file `NUCLEOS_DAEMON_TOKEN_FILE` names so the key itself
never appears in a launched process's environment. Each tool is classified by effect, which is how
the policy decides what an agent may call after reading untrusted text.

## Where data lives

### The database

State is one SQLite file, `nucleos.db`, in WAL mode, opened by `core/crates/nucleos-base/src/storage.rs`.
That module knows the mechanism only; each table is owned by one domain module that holds its own
SQL. Schema changes are numbered migrations under `core/migrations`, embedded in the binary. Settings
documents, runs, vcs requests, verify units, tree manifests, work nodes and the feed all live there.

### The data directory

`core/src/data_dir.rs` resolves the directory: `NUCLEOS_DATA_DIR` if set and non-empty, otherwise the
platform's per-user data directory for NucleOS. Inside it:

- `nucleos.db`, with its `-wal` and `-shm` siblings;
- `nucleos.lock`, the instance lock;
- a `logs` folder with the daemon's rolling logs.

Secrets are not here. API keys and the daemon token go to the OS credential store.

### Worktrees

Autonomous code runs never touch the owner's checkout. Each gets a disposable `git worktree`
(`core/src/execution/worktree.rs`). By default the trees live in `.nucleos-trees/<project>`, a
directory beside the project's parent folder, outside every checkout so nothing that can read the
checkout can read them. `NUCLEOS_WORKTREE_ROOT` overrides the root, and a root with a space in it
or a relative one is refused. A standalone run works on a branch named `nucleos/run-<n>`; a tree
job's branches are `tree/<tree id>/<name>`. A background collector reconciles orphaned directories.

## Core module groups

The core is one library crate, `nucleos-core`, with two crates around it: `nucleos-base`, the bottom
crate with storage and pure plumbing, and `nucleos-app`, the top modules nothing else reads. The
[Module map](../../core/MODULE_MAP.md) has one row per source file and is the contract; the
groups below are the ones a contributor meets first. [Core invariants](../../core/AGENTS.md)
lists the rules that hold across them.

**Execution.** `core/src/execution/` is running work. `runs` creates, provisions, spawns and ends a
run; `runner` is the boundary to the model CLI; `job` is the multi-node state machine over one
worktree; `worktree` manages the trees; `vcs` and `git_exec` are the git queue and the code that
performs its operations; `land` decides what a landing merges into; `scheduler`, `admission` and
`concurrency` bound how much starts at once. Search the Module map for the `execution` rows.

**Trees and nodes.** `core/src/tree_job/` is the daemon-side driver of a tree of nodes, from
manifest to landing, and `core/src/work_nodes.rs` stores the node hierarchy. `core/src/role_policy.rs`
turns a node's role into what it may do, and `core/src/node_scope.rs` fences the paths it may write.
Search for the `tree_job` and `work_nodes` rows.

**Verification.** `core/src/verify/` runs a worktree's tests and checks for a caller through a
persisted queue, caches green results by fingerprint, and runs the post-merge gate.
`core/crates/nucleos-base/src/verify_sched.rs` is the pure scheduler that picks the next unit.

**Governance and hooks.** `core/src/governance/` classifies tool calls by risk, and `core/src/hooks.rs`
applies the classifier at the CLI's hook points. Together with `core/src/auth.rs` they decide what
an actor may do.

**Claims and incidents.** `core/src/task_claims.rs` is the store of project-level tasks with one owner
each, which is how a detected problem becomes visible to every worktree of a repository.

**Conflict resolution.** `core/src/resolver.rs` finds escalated merges and hands each to an agent.

**Settings and projects.** `core/src/settings.rs` serves the stored settings documents, and
`core/src/project.rs` holds per-project rules.

**Conversations and channels.** `core/src/assistant.rs`, `core/src/chats.rs`, `core/src/council.rs`
and `core/src/channels` cover the assistant, chats, multi-model councils and messaging.

**Platform edges.** `core/src/sidecar.rs`, `core/src/health.rs`, `core/src/remote.rs`,
`core/src/central.rs` and `core/src/daemon_client.rs` are the seams to sidecars, machine readiness,
paired devices, multi-machine setups and the daemon's own clients.

Two structural rules keep this layout stable. A new concern is a new file with its own migration,
wired in `main.rs` and routed in `http.rs`, never extra SQL in `storage.rs`. And any code that
awaits between steps of an irreversible change must survive its future being dropped: a cancelled
run or a disconnecting client stops a task at its last await, so ownership goes through guards and
mutating handlers through `uncancellable` in `core/src/door.rs`. The reasoning is in the core invariants page.
