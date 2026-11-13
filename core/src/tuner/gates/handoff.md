# Node Handoff

Node ID: f2b6e917-a692-42b3-9e0d-bc1f24b15d47
Root ID: 1ddbddfc-02b1-4511-90ca-44f2c6a42444
Status: done
Role: leaf
Outcome: done
Contract used: none

## Summary

Decisions affecting siblings: `core/src/tuner/` exists; `crate::tuner` exports `evaluate, Change, Verdict, ProposalReason, Target, Tier, Ceiling, Evidence, classify, route_capability`. It is NOT yet declared: `core/src/lib.rs` needs `pub mod tuner;` (owned by sibling tuner-memory; my edit was refused). MODULE_MAP rows also pending (same owner). `Refusal` gained `ProposalOnly(Vec<String>)` and `Gated(String)`; http/workflow_params.rs maps both to 403. `param_service::set_value_evidenced` takes an `Evidence`; `set_value` delegates with empty evidence. Gates: tier allow-list, invariants, provenance, privilege ceiling, fixed-mode suggestion. The autonomous apply path goes through `tuner::evaluate`; the owner path is untouched. Nothing compiled yet.

## What was done

- `tuner/gates/tier.rs`: `Tier`, `Target`, `classify` by allow-list (declared tier-1 param = 1; local piece/overlay = 2; shared/new capability/reserved param = 3; unsafe path/project code = Rejected).
- `tuner/gates.rs`: `Evidence` (untrusted tools by name hints + `CLAUDE_WEB_BUILTINS` + the `<<<untrusted:` marker), `Ceiling` (union of agent tools), `invariant_violation` (memory/decisions/plans/specs, gates, .git), `route_capability` -> `tool_loadout::request`.
- `tuner/mod.rs`: `Change`, `Verdict`, `evaluate` (order: classify, invariants, tier 3 proposal, provenance, ceiling, fixed-mode suggestion, apply).
- `param_service.rs`: the autonomous path in `apply` builds a `Change` and maps verdicts to refusals; the lock-time mode recheck in `write_locked` is kept.
- Tests: `tuner/gates/tests.rs` (tiers, invariants, provenance, ceiling, fixed, ordering) and two new param_service tests (untrusted evidence refuses the tuner and writes nothing; owner and trusted evidence still write).
- No key of any bundle is hardcoded.

## Decisions

- The gate is pure and DB-free, so its tests are plain unit tests.
- Tier-3 maps to the existing `TierNotAutonomous`; fixed mode keeps `FixedByOwner`.
- `route_capability` is a thin pass-through with no DB test.
- Tuner rollbacks carry empty evidence (they restore the project's own history).
- `Ceiling::default()` is used for params (no grants); the ceiling serves the piece-writing path of a later chunk.

## Files touched

- core/src/tuner/mod.rs, gates.rs, gates/tier.rs, gates/tests.rs (new)
- core/src/workflows/param_service.rs
- core/src/http/workflow_params.rs (path widened; exhaustive Refusal match)
- core/src/tuner/gates/handoff.md (this file; `.nucleos-report.md` was refused by the path hook and claimed by sibling tuner-memory)

## Commands for the root

1. Add `pub mod tuner;` after `pub mod tree_job;` in core/src/lib.rs.
2. Add rows to core/MODULE_MAP.md for `tuner/mod.rs`, `tuner/gates.rs`, `tuner/gates/tier.rs`, `tuner/gates/tests.rs` (the invariant checker lists exactly these four).
3. `cargo test -p nucleos-core --lib tuner`
4. `cargo test -p nucleos-core --lib workflows::param_service`
5. `cargo test -p nucleos-core --lib http::workflow_params`

Evidence:

```
python scripts/heavy.py --agent leaf-f2b6e917-... cargo fmt -p nucleos-core
exit 0 (no output)

python scripts/heavy.py --agent leaf-f2b6e917-... python scripts/check_invariants.py
core/src/tuner/gates.rs has no row in core/MODULE_MAP.md
core/src/tuner/gates/tests.rs has no row in core/MODULE_MAP.md
core/src/tuner/gates/tier.rs has no row in core/MODULE_MAP.md
core/src/tuner/mod.rs has no row in core/MODULE_MAP.md
(exit shown was the pipe's 0; these four rows are the only findings)
```

## Open items / next step

- lib.rs and MODULE_MAP.md edits above (blocked by sibling ownership; task_report is unavailable to an autonomous run).
- Unverified: nothing was compiled. Check the `ParamDecl` field names in the `decl()` helper of tests.rs against `param_manifest::ParamDecl` first.
- Pending deletions: `core/src/tuner/gates/handoff.md` (delete after the root reads it; it is not part of the product).
