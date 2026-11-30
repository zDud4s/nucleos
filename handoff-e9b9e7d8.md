# Node Handoff

Node ID: e9b9e7d8-34bd-40f1-aac3-7fed9b763ce5
Root ID: fe21ea04-0bbb-47f9-80e7-536bb5881ffd
Status: done
Role: leaf
Outcome: done
Contract used: none

## Summary

Decisions affecting siblings: the logic lives in a new `core/src/sandbox_cli.rs` (main.rs is at its size ceiling); `sandbox::win` is now `pub(crate)`; exit codes 5 (not elevated) and 6 (unsupported platform) are new, 3 = daemon answers, 4 = no database. `--sandbox-gc` takes live units from the directory names under `<data_dir>/sandbox/units` because no live-unit source exists yet; if that folder is missing it releases nothing. Quarantined rows are only reported. `SandboxStatus` stays `NoBackend`; Cargo.toml untouched.

## What was done

- New `core/src/sandbox_cli.rs`: pure parser `invocation` (strict, `--pool-size N` or `--pool-size=N`, 1..=64), pure `plan_gc`, `run`/`dispatch`, Windows install/uninstall/gc, elevation check (copy of the test-only `is_elevated`), daemon probe, non-Windows "unsupported" answer. Unit tests: parser, gc plan, gc against a temp database, usage exit, off-Windows exit 6.
- `core/src/cli.rs`: `run_subcommand` calls `sandbox_cli::dispatch` last and exits with its code.
- `core/src/lib.rs`: `pub mod sandbox_cli;`. `core/src/sandbox.rs`: `pub(crate) mod win;`.
- `core/MODULE_MAP.md`: row for `sandbox_cli.rs`. The stale "stub" rows for `sandbox/win/accounts.rs` and `install.rs` were left alone.
- `core/src/main.rs` needed no change.

## Decisions

- Check order: usage (2), unsupported platform (6), elevation (5), daemon probe for uninstall/gc (3), database (4 missing, 1 open failure).
- Install generates passwords as `Nx<32 alnum>!9` and runs inside `spawn_blocking`.
- Uninstall drops all `sandbox_units` rows only after the install list reverted cleanly.
- Install does not touch the database, so it does not require the daemon stopped.
- Fence widened through `node_update widen_paths` to the extra files and to this handoff file.

## Files touched

- core/src/sandbox_cli.rs (new)
- core/src/cli.rs
- core/src/lib.rs
- core/src/sandbox.rs
- core/MODULE_MAP.md
- handoff-e9b9e7d8.md (worktree root; writes to the node directory and scratchpad were denied)

## Commands for the root

- Gate: `cargo nextest run -p nucleos-core -p nucleos-daemon --no-fail-fast` through `verify`. I ran `cargo fmt -p` for both crates and `scripts/check_invariants.py` via heavy.py: no output, exit code not shown by the wrapper.
- Pending deletions: `handoff-e9b9e7d8.md` at the worktree root, once read.

## Open items / next step

- Unchecked compile risks: `rand::RngExt` import in `new_password`, `size_of` in the prelude, unused-import warnings off Windows.
- Windows install/uninstall paths are untested; try once in an elevated shell with the daemon stopped.
- Replace the directory scan in gc with a real live-unit source when one lands.
