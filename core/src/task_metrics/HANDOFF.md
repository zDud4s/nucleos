# Report

Node ID: 455fdddf-c069-4e8f-9757-ff63a437ca76
Root ID: 1ddbddfc-02b1-4511-90ca-44f2c6a42444
Status: done
Role: leaf
Outcome: done
Contract used: none

## Summary

Decisions affecting siblings: migration 0306 (`task_metrics`, `task_interventions`); API in `core/src/task_metrics/`: `ingest::{ingest_trees, ingest_prompt, ingest_devtime_corrections}`, `reads::window_metrics`, `model::{SizeClass, InterventionKind, InterventionVocab, classify_prompt}`.

No task entity existed, so a task = a tree job: request = `tree_jobs.created_at`, integration = `specs.landed_at`, size class from leaf count, tokens/cost from `tree_cost`, corrections from devtime; other intervention kinds via `ingest_prompt` with a caller-supplied vocabulary. Memory flag set once at first integration from a caller snapshot. Reads: per-window, per-size-class aggregates of the four metrics. Generic, no project key.

BLOCKER (outside owned paths): `core/src/lib.rs` needs `pub mod task_metrics;` (before `pub mod tree_cost;`) and `core/MODULE_MAP.md` needs 4 rows (`task_metrics/mod.rs`, `model.rs`, `ingest.rs`, `reads.rs`). Both are owned by sibling `tuner-memory`; widen_paths was refused (409) and task_report is unavailable to autonomous runs. Until a parent adds them, the module is not compiled and check_invariants reports the 4 missing MODULE_MAP rows. `.nucleos-report.md` was also refused (owned by the sibling), so this handoff lives in this file. Nothing was compiled.

## Validation

- `python scripts/heavy.py --agent leaf-455fdddf-c069-4e8f-9757-ff63a437ca76 cargo fmt -p nucleos-core`: ran (output tail empty).
- `python scripts/check_invariants.py`: reported only the 4 missing MODULE_MAP rows for task_metrics.
- Cargo test to run once lib.rs is registered: `cargo test -p nucleos-core task_metrics`

## Risks

Never compiled; sqlx tuple typings and the reads test helper (clippy too_many_arguments) may need a touch-up.

## Assumptions

`work_nodes.root_id` = `tree_jobs.root_node_id` and `tree_jobs.project_id` populated (unverified). Toolchain 1.97.1, so `Option::is_none_or` is available.

## Pending deletions

`core/src/task_metrics/HANDOFF.md` (this file, once read).
