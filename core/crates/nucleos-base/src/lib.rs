//! The bottom of the núcleo: storage, the test database, process and gate plumbing, and the other
//! modules that name nothing above them.
//!
//! Split out of `nucleos-core` so an edit higher up does not recompile these, and an edit here does
//! not have to wait for the rest of the workspace before its own tests run.
//! `nucleos-core`'s library re-exports every module at its root (`pub use nucleos_base::storage;`),
//! so `crate::storage::...` there still names the same thing.
//!
//! `testkit` exposes the fixtures the crates above use in their own tests.

#![cfg_attr(all(feature = "testkit", not(test)), allow(dead_code, unused_imports))]
#![allow(clippy::new_without_default, clippy::should_implement_trait)]

pub mod agent;
pub mod autostart;
pub mod backup;
pub mod blob_store;
pub mod browser_client;
pub mod browser_policy;
pub mod command_reader;
pub mod commands;
pub mod detect;
pub mod feed;
pub mod gate;
pub mod gate_trunk;
pub mod handoff;
pub mod inspect;
pub mod instance_lock;
mod interrupt;
pub mod join;
pub mod keep_awake;
pub mod logging;
pub mod maintenance;
pub mod mentions;
pub mod notes;
pub mod notify_policy;
pub mod pressure;
pub mod process_tree;
pub mod project_exit;
pub mod prompt_budget;
pub mod recurrence;
pub mod router_client;
pub mod search;
pub mod secrets;
pub mod storage;
pub mod supervise;
pub mod team_notes;
pub mod test_select;
#[cfg(any(test, feature = "testkit"))]
pub mod testdb;
pub mod tests_map;
pub mod token_store;
pub mod transcribe;
pub mod trust;
pub mod verify_sched;
pub mod wake;
pub mod warm;
pub mod web_client;
pub mod write_latency;
