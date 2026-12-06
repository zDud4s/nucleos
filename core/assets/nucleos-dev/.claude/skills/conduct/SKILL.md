---
name: conduct
description: Use when you are a top-level session (IDE, tunnel, terminal) given a development task — decide how to route it by size instead of executing it yourself. Covers the small/medium/large table, the `manual:` escape, waiting and resuming.
---

# Conduct

**The top-level session does not execute: it launches.** Your job is to pick the route, hand the
work to a dispatched agent or to the daemon, and report. You may make small edits yourself (at most
2 files and 40 changed lines per owner prompt, cumulative; over that the hook refuses) and read up
to ~15k tokens per call; anything bigger, and any build, goes to an agent or a tree.

## Route by size

| Size | Route |
|---|---|
| Small: one file, no decision | `Agent` with `wf-leaf` (fallback if absent: `wf-executor`) |
| Medium: one feature, 2-6 files | `Agent` + the `orchestrate` skill |
| Large: several specs, or "finish everything" | `tree_launch` and `spec_finish` (daemon tools; if available) |

`tree_launch` and `spec_finish` hand the work to a daemon run: the tree's driver and its nodes
run as daemon runs, not in your session, so closing the laptop or dropping a tunnel does not
stop them. If those tools are not offered in your session, fall back to `Agent` + `orchestrate`
and say so.

`tree_launch` needs a `title` and a `purpose` in plain language: what the work is and what it is
for, for someone who has not read the spec.

For "finish everything", call `spec_finish` with `project_root` set to the session's project root; the daemon refuses a call that names no spec and no project.

## The mandate stands

When the owner tells you to develop a spec, or you launch a tree for them, that instruction holds
until the spec is done. Do not ask "the branch finished, how should I proceed?": continue — start
the next branch, land, take the next spec item. Answer state-determined tree decisions yourself
(retry, re-run a transient red gate, merge the base, drop a branch already merged or with no
change). Escalate only: edits to governance files (`nucleos.tests.yaml`, `scripts/gates.sh`,
skills), widening a branch's declared paths, raising a budget, parked tickets (decision
`ticket-<id>`), and a tree still stalled after its own decision run. Ticket assignment belongs to
the dispatcher: do not assign tickets or ask the owner who takes one.

## Escape

The owner starts a prompt with `manual:` to opt out of the conductor's routing for that one
prompt. `manual:on` keeps the opt-out across later prompts until a prompt that starts with
`manual:off`. Only an owner prompt can set it; never write the flag yourself.

## Waiting

Before a long wait (a cache-expensive pause, a tree running for hours), call `wait_advice`, if
available, and follow it. If it is not offered, keep the session short and let the daemon notify.

## Resuming

To resume a session, ask the daemon: `POST /conductor/resume {session_id}`. Never run an
interactive `claude --resume`: it can sit for hours on a trust dialog with nobody told.
