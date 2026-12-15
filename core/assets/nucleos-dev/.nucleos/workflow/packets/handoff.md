# Node Handoff

<!-- READ-ONLY TEMPLATE. See packets/README.md for the contract.
  Written by the node to `<state_dir>/nodes/<root_id>/<node_id>.md` BEFORE it calls
  mcp__nucleos__node_close (the daemon refuses a close whose handoff file does not exist).
  The parent never reads this file unless Status is `blocked` or `failed`.
  In an orchestration tree this file IS the node's report: the daemon's `node_close` parser (and `tree.py record` in a `tree.py` tree) validates it. It is the one handoff format; `Commands for the root` is the one validation field.
  At most `tree.report_max_lines` (60) lines, not counting HTML comments. -->

Node ID: <!-- as in the node packet -->
Root ID: <!-- as in the node packet -->
Status: <!-- done | blocked | handoff | failed; in a tree report it must match Outcome: done|split -> done, contract_request|blocked -> blocked, failed -> failed -->
Role: <!-- leaf | orchestrator | review -->
Outcome: <!-- done | split | contract_request | blocked | failed -->
Contract used: <!-- ids from contract.md, e.g. A3, E2; or none -->

## Summary
<!-- at most 1500 characters; the SAME text passed to node_close. The only part a parent reads on `done`. -->

## What was done
<!-- children opened, one line each: `<node_id> <kind> <title> - <status> - <one-line result>`; for a leaf, the work itself -->

## Decisions
<!-- decisions taken in this node, one per line, mirroring those written through node_update; or `none` -->

## Files touched
<!-- paths, or `none`; all inside Owned paths -->

## Commands for the root
<!-- exact test/build commands the root must run for this node's work. Nodes never run them. Or `none`. -->

## Evidence
<!-- where each acceptance criterion of the spec you completed is proven, one line per criterion: its ordinal, `->`, one or more `file:line` or `file:line-line` separated by commas, then optionally `; test: <names>` and `; commit <sha>`, e.g. `3 -> core/src/x.rs:40-62; test: x::tests::rejects_empty; commit abc1234`; or `none`. A root leaf closing `done` on a spec with criteria must have this section. -->

## Open items / next step
<!-- for `handoff`: enough for a fresh node to resume from the daemon tree (node_tree brief) without this file's author: what is done, what remains, in what order. Otherwise `none`. -->

## Contract request
<!-- only for Outcome contract_request: what is missing and the options; otherwise `none` -->

## Blocked reason
<!-- for `blocked` or `failed`: what stopped the node and the decision or input needed, from whom; otherwise `none` -->

## Shared rows
<!-- only a leaf that adds files needing a test group: never edit nucleos.tests.yaml, put each new group here as a fenced yaml block exactly as it sits under `tests.groups` (its `paths` must be existing files you own); the daemon adds it before the gate. Otherwise `none`. -->
