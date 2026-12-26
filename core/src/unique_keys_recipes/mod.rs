//! What to do about a unique-key collision the detector ([`crate::unique_keys`]) found, by the
//! recipe of the set's kind and tool:
//!
//! - `timestamp`: nothing.
//! - `graph`: a leaf runs the tool's merge command, then the gate re-runs.
//! - `sequential`: the files the branch added that were never applied anywhere are renumbered after
//!   the base's highest key, with a warning; when only applied files collide, a decision is opened
//!   and nothing changes.
//! - unknown tool: a decision is opened and nothing changes.
//!
//! - [`plan`]: the PURE choice of action.
//! - [`run`]: reads the facts from git, renames, and opens the decision.

pub mod plan;
pub mod run;

#[cfg(test)]
mod tests;

pub use plan::{Action, Facts, Rename, merge_task, plan};
pub use run::{Resolved, resolve};
