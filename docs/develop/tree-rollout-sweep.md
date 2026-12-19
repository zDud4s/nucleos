---
title: Tree rollout sweep
description: What the stalled-tree sweep does to the jobs that are open when it rolls out, and what it never does.
---

This page was written on 2026-12-12 from a read of `core/src/tree_job/stalled.rs`. It changes no code.

## Method and what it could not see

- The rules below come from reading `stalled.rs` (`check`, `quiet`, `STALL_SECS`, the guards and the `ladder::Kind::Stalled` ladder). Nothing was run.
- The data came from one read-only call, `tree_status` on the job that wrote this page. The tool that lists every open job (`list_jobs`) is refused to an autonomous run, and the daemon database is denied to one. **The full list of jobs open at rollout was not reachable, so none is named here beyond the one below.** No id has been guessed.
- To list the rest, run `list_jobs` with `live: true` from an interactive session on the day of the rollout and apply the table below to each job.

## What one sweep does to a job

`stalled::check` runs per job on each driver pass. It never closes a job. It does one of these:

| Job at the sweep | Result |
|---|---|
| Terminal (`JOB_TERMINAL_STATE`) | Nothing. Only gate tickets and views are skipped. |
| `after::is_waiting`, waiting on admission (queued branch start or `root_pending`), a node run is live, a decision is open, a node is paused on the weekly quota until a reset, a gate ticket is queued or running, or `land_owner::waiting` | Nothing: this is waiting, not a stall. |
| Changed less than `STALL_SECS` (30 min) ago | Nothing. |
| Otherwise (quiet for 30 min or more, nothing running, nobody asked) | One feed line `work_tree_stalled` per episode, then one rung per 30 minutes. |

The rungs of `Kind::Stalled`, each one restarting the 30 minutes:

1. Nudges (`UNKEYED_RETRIES` = 4): drop every branch's stale merge backoff; the driver looks again.
2. One diagnose run on the node the job waits for. With `autonomy.tree_decides_itself` it is the tree's own decision run, while `decision_runs_per_node` (3) and `decision_runs_per_job` (10) allow.
3. The owner is asked (`decisions::park_or_ask`). This question carries no default answer today; it is tracked in a ticket. The answer is a fresh allowance.

So a stalled job is **parked on a decision**, about 3 hours after its last change at the earliest (4 nudges and the diagnose run, 30 minutes apart, then the question). A job whose node has no run to follow, or whose decision-run caps are spent, skips the diagnose rung and asks sooner.

Jobs that close at rollout, and why: **none by the sweep**. A job leaves `open` only by finishing, by `tree_abandon`, or by the owner's answer to the stalled question. The sweep stops being silent about a job that did stop moving; it does not end it.

## The jobs seen on 2026-12-12

| Job | State | Sweep outcome |
|---|---|---|
| `spec-3560f79cd362-r1-e768197b` (the job that wrote this page) | `open`, updated 2026-12-12 21:53 UTC; 3 branches `building` (one leaf with a gate ticket running, `waiting_on_verify`), 15 merged, 4 dropped; one branch start queued on `max_live_branches_global` 8 of 8; no open decision | Untouched: a gate ticket waits on verify and a start waits on admission, both guards above. |

A job that opened before the stalled sweep existed will show on its first pass with a quiet time of the whole period it sat idle, so it goes down the rungs from the first nudge, not from nothing: it gets the feed line at once, and the owner's question after the rungs above. Check the feed for `work_tree_stalled` lines in the first hour after rollout; each names the job.

## Not configurable yet

`STALL_SECS` (30 min) and the nudge count are constants, not keys of `autonomy:` in `speed.yaml`; a ticket tracks the hardcoded autonomy limits.
