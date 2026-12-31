//! The integration-test files `main.rs` compiles into the daemon's unit-test binary (only under
//! `cfg(test)`), kept out of `main.rs` so it holds startup code alone.

// The file-reading guards under `core/tests/`. They only read files, so they run inside a unit-test
// binary rather than as integration tests (which made every `cargo test` build this executable a
// second time). They live in THIS crate's tests and not in `nucleos-core`'s because they read the
// sources of every crate (base, core, app and this binary): the gate narrows its crates to the ones
// a diff reaches, and this one is the only crate every core diff reaches, so an app- or daemon-only
// change still runs them. Their paths are computed from `core/`, two levels above this package.
#[cfg(test)]
#[path = "../tests/module_map.rs"]
mod module_map;

#[cfg(test)]
#[path = "../tests/file_size.rs"]
mod file_size;

// The phase-4 guards: no v1 Telegram plumbing left, shared routes still used.
#[cfg(test)]
#[path = "../tests/no_legacy_telegram.rs"]
mod no_legacy_telegram;

#[cfg(test)]
#[path = "../tests/routes_still_used.rs"]
mod routes_still_used;

// No engine named outside engines/adapters/ except a list that only shrinks.
#[cfg(test)]
#[path = "../tests/engine_names.rs"]
mod engine_names;

// Every data backfill under `core/src` is registered by `main.rs`.
#[cfg(test)]
#[path = "../tests/backfills_registered.rs"]
mod backfills_registered;

// The legacy 4-digit migration numbering is frozen.
#[cfg(test)]
#[path = "../tests/migration_numbers.rs"]
mod migration_numbers;

// memory.md and decisions.md are generated: no skill may tell an agent to edit them.
#[cfg(test)]
#[path = "../tests/context_files_are_generated.rs"]
mod context_files_are_generated;
