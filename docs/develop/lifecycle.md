---
title: Lifecycle of work
description: How a run, a tree of nodes, the verify queue, the merge queue and incidents move from start to finish.
---

Work in NucleOS passes through a few queues, each with one job. A run executes an agent in a
worktree. A tree coordinates many runs. The verify queue measures worktrees. The vcs queue is the
only door through which git state changes. Incidents keep one problem from being fixed twice. This
page follows each in order; [Architecture](architecture.md) has the process layout around them.
[Autopilot](../use/autopilot.md) describes the same flow from the owner's side.

## A run

A run is one agent CLI session. Its row lives in the `runs` table, and the domain code is
`core/src/execution/runs.rs` and the files under `core/src/execution/runs/`.

### Creation

Every kind of run enters through a function in `core/src/execution/runs/create.rs`, and all of them
end in `create_run_with`. The entry points differ in what they hand the run to start from:

- an ordinary run named by the owner or an automation;
- a run that is given its work already staged, such as a merge conflict the daemon put in place;
- a correction run opened over a reverted merge, born on a fix branch;
- a node or an item of a job, or a node of a tree, which inherit a worktree that already exists.

What a run starts from is the `Provisioning` enum in `core/src/execution/runs/provisioning.rs`: a
job node, a conflict resolution, a job item, a correction or a tree worktree. It is an enum, not a
pair of options, so a run cannot be handed two starting points at once.

A run has a mode. `shadow` is plan-only, and `worktree` is an autonomous code run that requires a
project and its root. Other modes, such as `real`, are not autonomous code runs.

### Provisioning

A standalone `worktree` run is provisioned in a fixed order:

1. **Concurrency slot.** `core/src/execution/concurrency.rs` claims a slot for the owner of the tree.
   A full project answers with a busy refusal instead of starting. The claim is idempotent per owner,
   so a retry reuses its slot.
2. **Disk room.** A batch item is refused when the disk cannot hold another build directory. That is a
   different refusal from busy, so a batch that cannot have its third item can come out smaller.
3. **Worktree.** `core/src/execution/worktree.rs` creates the tree on a `nucleos/run-<n>` branch and
   records a `worktrees` row. Job nodes and tree runs write no row: the job or tree already owns the
   tree, and a second owner would give the collector two.
4. **Environment and tool policy.** `run_env` assembles the one environment every launched session
   gets, and `core/src/execution/runs/policy.rs` decides what the run may do.

A run stranded at `running` or `awaiting_approval` keeps its concurrency slot and counts against its
project's limit, which is why cleanup must not depend on code after an await; see the
cancellation-safety rule in [Core invariants](../../core/AGENTS.md).

### Phases

Phases belong to nodes, not to the run row. A job runs its nodes in a sequence such as plan,
implement, gate and review, each in a fresh context window, sharing state through the files in the
worktree rather than a transcript (`core/src/execution/job.rs`). A tree node gets a role-specific
block of instructions from `core/src/phase_prompt.rs`, identical for every engine. A job's graph is
walked by `core/src/execution/job/engine.rs`, and the pure `next_step` in `decide.rs` decides what
follows each outcome.

While the CLI runs, the process is launched by `core/src/execution/runner.rs`, the boundary to the
model. The run's stream is folded into live state, a turn ceiling is enforced from the transcript,
and heavy shell commands wait on the admission book (`core/src/execution/admission.rs`) so the
machine is not asked for more builds than it has cores for.

### Gates and verification

When the CLI exits, the run's terminal status is written once, in `spawn.rs`. For a completed
standalone run with a command gate, the daemon then runs the project's gate over the worktree. The
gate reports one of three results (`core/crates/nucleos-base/src/gate.rs`): `Passed`, `Failed` with an
exit code, or `Errored` with a reason. Failed and errored stay distinct on purpose. A non-zero exit
says the code is broken; a gate that could not start says nothing was measured. The result is stored
on the run as its gate status.

Job nodes and tree runs are not gated at this point. The job or tree driver gates each branch itself
through the verify queue, described below.

An agent can also ask for a verification mid-run through the `verify` tool. If the verdict arrives
after the turn ended, `core/src/execution/runs/verify_wake.rs` hands it back, either as a later turn
of a live run or by resuming an exited run under per-lineage and per-project caps.

### Completion and termination

A run ends as `completed`, `failed`, `cancelled`, `interrupted` or `timed_out`, or pauses as
`awaiting_approval` while a person decides something. `finalize_termination` in
`core/src/execution/runs/lifecycle.rs` is the single arbiter that ends a run's task, reached by
cancel and by an approval pause. At startup, runs still `running` are marked `interrupted` and
approvals with no live proposal are reconciled.

## A tree of nodes

A tree job coordinates many nodes over one feature. The driver is `core/src/tree_job/`; the node
store is `core/src/work_nodes.rs`.

### Roles and branches

Nodes form a hierarchy. `core/src/role_policy.rs` defines four roles: root, orchestrator, leaf and
reviewer. The role is read from the node's row, never from what the caller claims, and the least
privileged role is used when it cannot be resolved. Orchestrators plan and split work and start
child nodes; a leaf does the work on paths it owns; a reviewer owns no paths and only reads and
reports. `core/src/node_scope.rs` is the fence on those paths: a write by a node to a file outside
its owned globs is refused by the hook, unless the file is in the shared list. A node can ask to
widen its paths, which is recorded as a decision.

Each branch of a tree is a worktree on `tree/<tree id>/<name>`, opened by `core/src/tree_job/open.rs`
from the feature branch. The feature branch itself is made from the project's integration branch.
A branch moves through these states (`core/src/tree_job/model.rs`): `queued`, `open`, `building`,
`gating`, `green`, `red`, `reviewing`, `fixing`, `merged`, `parked` and `dropped`. `merged`,
`parked` and `dropped` are terminal for a branch. A parked job is still live, so that a restart can
resume it.

A node closes only against its checklist: every item done, or one marked blocked
(`core/src/tree_job/checklist.rs`). The driver's tick, `core/src/tree_job/driver.rs`, advances every
unfinished job one step at a time: gate a branch that reported, start a fix for a red one, queue or
settle a merge, close finished nodes, and land.

### Gate, fix and land

A branch's gate is a verify ticket. At most one ticket exists per branch and HEAD, and it is
remembered on the branch, so the same HEAD reuses it even across a daemon restart. A red branch
first catches up with the feature branch through the vcs queue, then gets a fix run. When the
branch is green it is merged to the feature branch through the queue. After all branches merge, the
whole tree is verified at the landing tip, and a red there starts the root node again as a "fix the
integrated tip" run.

### Healing and parking

The driver prefers a bounded answer to a question for the owner. `core/src/tree_job/ladder.rs` is the
single ladder behind every retry limit. For each kind of failure (among them a handoff chain, a dead
run, a watchdog failure, a red gate, a conflict, a landing, a merge and a stall) it does three things
in order: retry after a backoff, then start one diagnose-and-decide run
(`core/src/tree_job/rescue.rs`), then park and ask the owner. Persisted counts mean a restart does
not reset the allowance.

Parking has its own repairs. A watchdog starts a node that lost its session and ends a run whose
lease of life expired, so it can be relaunched (`core/src/tree_job/watchdog.rs`). A park whose
decision has gone is resumed to `green` so the driver can merge it, and a job whose
unfinished branches are all parked for a day gets one ownerless "stale park" decision
(`core/src/tree_job/park_heal.rs`). Some parks are settled by the driver itself when the cause is
clear: a stale base, an infrastructure red, a node that could not start on a lock. A decision the
owner answers relaunches the node (`answer_and_relaunch`); an owner-only question is never
answered automatically.

### Decision triage

When a decision is created, the daemon triages it once on the cheapest configured engine. The class is
`noise` (nothing to act on), `technical` (an agent can settle it) or `owner` (only a person can), and
the triage may attach a `proposed_answer`. Triage only proposes: it never answers a decision. The
result is stored on the decision, so a second pass over the same decision reuses it. Triage fails open:
if the engine is unavailable or its output is unusable, the decision stays unclassified and the plain
`decision.created` event is emitted as before.

The decision events route and the decision list carry `triage_class` (absent when unclassified) and
`proposed_answer`, and accept `class=technical,owner` to filter by class. Finishing a triage emits a
`decision.triaged` event. `scripts/decision_watch.py` follows `class=technical,owner` by default, so a
conductor monitor sees each line with its class and proposal and no noise; `--class` changes the set and
`--include-unclassified` drops the filter, still hiding noise, to show decisions whose triage failed.

## The verify queue

`core/src/verify.rs` is how the daemon measures a worktree for a caller. A caller names a kind,
`check` or `test`, and a scope: `own` (what the caller changed), `scope` (what the branch changed
since its base) or `full` (the project's gate command). The pure planner in
`core/src/verify/plan.rs` turns the project's test map and the changed paths into units. The
answer is a ticket, and its state is always derived from the `verify_runs` rows, never stored, so a
status read cannot disagree with what ran.

Before queueing, a unit's fingerprint (`core/src/verify/fingerprint.rs`) is compared with the green
cache. An equal fingerprint reuses the result and the unit is recorded as skipped. A queued unit that
the same caller superseded with a newer HEAD ends as `superseded`, neither a pass nor a red.

The executor (`core/src/verify/exec.rs`) is a persisted queue worked by a loop. The pure scheduler
in `core/crates/nucleos-base/src/verify_sched.rs` picks the next unit from the free machine capacity
and each project's last start. Lower priority numbers go first: the owner, then a fix's re-gate,
then a new branch's gate, then the post-merge gate's background work. A head that does not fit
blocks the queue, so heavy units are not starved. A cargo unit runs behind the heavy-command
broker (`scripts/heavy.py`) even when the machine configured no broker prefix. A brokered unit's
warm dir is pinned against the disk-cap sweep only once the broker reports the job started: the
broker writes `$NUCLEOS_START_MARKER.seen` when it queues the command and `.started` when it admits
it, then waits for the sweep's removal guard (`$NUCLEOS_START_GUARD`) to be gone before it spawns,
so a queued job's dir can be reclaimed and an admitted job's never is. A unit whose broker writes
no `.seen` mark keeps its dir pinned from the claim.

Callers are a closed set (`core/src/verify/caller.rs`): the owner, a run, a job, the merge queue,
the post-merge gate and its helper probes. A run key can only verify as that run. The owner's view of
the queue, and cancelling a unit, are owner-only routes. Orphaned units are reaped after their timeout
plus a grace period.

## The vcs merge queue

Git's index and refs are shared state with no lock another process can wait on, so
`core/src/execution/vcs.rs` serializes before anything reaches an argv: at most one operation per
repository, keyed on the repository's git common directory, so two projects naming one checkout still
share a queue. Operations are typed (merge, push, tag, fetch and others), and agents reach the
queue through the `vcs_request` and `vcs_ticket` tools.

### Admission

A request's origin decides its starting status (`core/src/execution/vcs/queue.rs`). A person's
request, from the app or from an editor session redirected to the queue, starts `queued`. A request
from a run or a job is autonomous and starts `awaiting_approval` unless the project declared that
operation kind in advance. A declaration brings the approval, while the origin still records who
asked. The daemon's own landings, such as a conflict resolution a resolver finished, carry the
consent of the original merge. `core/src/execution/land.rs` is the one place that builds a merge: the
target is the project's recorded integration branch, which must exist, and is never read off any
checkout's HEAD.

### Execution and outcomes

A worker claims the oldest queued request of a repository with one conditional update, so there is no
select-then-update race. An executor performs it. The outcomes
(`Outcome` in `queue.rs`) are:

- `succeeded`, with the resulting sha;
- `failed`, which includes a raced publish;
- `blocked`, when the target worktree's uncommitted files are in the way;
- `escalated`, when a person now owns it, which is what a conflicting merge becomes;
- `awaiting_owner` and `awaiting_gate`, which are not terminal.

If the target moves several times while a merge is being computed, the row gives up and says so.
Requests whose submitting run already ended are retired before every claim.

### Conflicts

An `escalated` merge releases the repository, so other projects' merges carry on. The resolver
(`core/src/resolver.rs`) is a separate loop that finds escalated merges, stages the conflict in a
worktree of its own, and starts a resolution run through `core/src/execution/runs/resolution.rs`. A
resolution that finishes is verified, formatted and gated before it is submitted back through the
queue as a marked landing that never spawns a resolution of its own. Attempts are bounded
(`MAX_RESOLUTION_ATTEMPTS`), and a resolution that threw work away is refused. The resolver also
settles escalations nobody needs to handle: a source or target branch that is gone, or a branch
already merged.

A tree does not wait on the resolver forever. If none picks the conflict up within a grace period
(`RESOLVER_GRACE`, 15 minutes), the driver counts one attempt and starts the tree's root node as a
resolve-conflict run that merges the integration branch into the feature branch
(`core/src/tree_job/land_conflict.rs`). The owner is asked only when no resolver can start or the
ladder is spent.

### Owner approval for protected files

A merge that changes `nucleos.tests.yaml` to content the owner has not approved does not publish.
The queue computes the merge, records the blob it would introduce, and parks the row as
`awaiting_owner`. Nothing is published. When the owner approves, `approve_for_owner` in
`core/src/execution/vcs/tickets.rs` puts the row back to `queued` and records the approved blob; the
next execution passes only if the merge carries exactly that blob. A refusal fails the row with a
reason that tells a session not to retry. Other files that an integration step runs are handled the
same way, and the feed line names what is being approved. The reasoning is that an agent must not
be able to weaken the tests that judge its own work.

A push of the integration branch is held as `awaiting_gate` until the post-merge gate has judged
the tip green; the daemon, not a person, releases it.

## Incidents

An incident is a problem the daemon detects, recorded as a task with one owner per project so that
the other worktrees see who has it instead of fixing it twice. The store is
`core/src/task_claims.rs`: a task is either an `incident`, created by the daemon, or `declared`,
created by an agent. Its status runs `probing`, `open`, `claimed`, then `done` or `abandoned`. A claim
is a compare-and-swap, idempotent for the same holder. A holder that is a session or a verify unit
keeps its claim by lease, a run or a job by its own table; a dead holder's claim reopens before the
next launch.

There are two main sources.

**`master-red`.** The post-merge gate (`core/src/verify/postgate_worker.rs`) runs the full gate in a
dedicated worktree at the integration branch's tip, for projects whose rules enable it. A red is handled one
action per tick: a recheck of the same sha to rule out a flake, then a bisection over the merges
since the last green. A culprit can be reverted, if the owner turned that on, and the correction is
opened as a run on a fix branch. Each step is recorded in `postgate_state`, and the red is
mirrored as an incident (`core/src/verify/postgate_worker/incident.rs`) so sessions, runs and the
land gate can see it. The mirror is fail-open: the gate owns the red, and the incident only
publishes it. A branch whose gate fails the same tests as the incident holds counts as inheriting
the base's red rather than breaking anything itself, and a red that other worktrees show too is
quarantined as a flake.

**Red CI.** A pushed sha whose CI fails opens or grows one `ci-red:<branch>` incident per branch, and a
later green closes it (`core/src/automations/ci_incident.rs`). The failed log is untrusted text and
goes only into a bounded excerpt, never into the title.

## The reorderable pending queue

Trees that wait for a start slot form one pending queue. Inside a lane, `rank` sorts before
`created_at`; the VIP lane (`priority: true`) starts before the normal lane. Only waiting work is
queued and movable: a move never preempts a running tree. The owner reads and changes it through
`GET /trees/queue` (`[{id, lane, rank, reason}]` in start order) and
`POST /trees/{id}/queue_move` (`{"to": "front" | "back" | <index>}`), which the MCP tools `tree_queue`
and `tree_queue_move` wrap. `tree_launch` takes an optional `front: true` to enter at the front of its
lane. `tree_queue_move` is owner-level: it is refused from a run of a tree job.
