//! Unique-key sets: identifiers that must stay unique across branches (migration numbers,
//! revisions, versions), declared per project in `project.json` and checked by a PURE detector.
//!
//! No network, no DB, no compiling: the detector reads file names and, for `graph` sets, the
//! revision lines of the files it is handed. Later phases call [`detect`] at the first step of a
//! gate and on every merge.
//!
//! - [`config`]: the `unique_keys` schema and its reader for `project.json`.
//! - [`detect()`]: `detect(set, base, branch) -> Vec<Collision>` plus the recipe hint per kind.
//! - [`alembic`]: the minimal `revision` / `down_revision` reader behind `graph` sets.
//! - `django`: the `dependencies` / `replaces` reader and per-app heads behind Django's graph.
//! - [`applied`]: what counts as applied (base branch, any tag, declared environments).

pub mod alembic;
pub mod applied;
pub mod config;
mod detect;
mod django;
mod glob;

/// PURE: the glob of `paths` declarations, for callers outside this module (`resolver::derived`).
pub(crate) fn path_matches(pattern: &str, path: &str) -> bool {
    glob::matches(pattern, path)
}

#[cfg(test)]
mod tests;

pub use applied::{Applied, EnvironmentFiles, applied};
pub use config::{Compare, Environment, Kind, UniqueKeySet, load, parse_project_json};
pub use detect::{Collision, CollisionKind, FileEntry, detect, recipe};
