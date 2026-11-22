//! Tree jobs: the daemon-side driver of a tree of work nodes, from manifest to landing.

pub mod after;
mod already_landed;
mod auto_default;
pub mod auto_resolve;
mod autofmt;
#[cfg(test)]
mod autofmt_driver_tests;
pub mod branch_start;
pub mod budget;
pub mod checklist;
mod checkpoint_ctx;
pub mod close;
pub mod commands;
pub mod decision_tools;
pub mod decisions;
pub mod docs_paths;
pub mod driver;
pub mod engine;
mod final_verify;
mod gate;
mod gate_summary;
#[cfg(test)]
mod gate_tests;
mod ghosts;
pub mod handoff_park;
pub mod heartbeat;
pub mod http;
mod ladder;
pub mod landing;
mod merge_recovery;
pub mod model;
pub mod nested_prompt;
pub mod nesting;
#[cfg(test)]
mod nesting_e2e;
mod no_change;
pub mod node_run;
pub mod obsolete;
pub mod open;
pub mod partition;
mod path_fence;
mod pending_start;
mod relaunch;
pub mod report;
mod rescue;
mod retry;
pub mod root;
mod root_disk;
mod root_orphan;
pub mod root_pending;
pub mod run_end;
mod stalled;
pub mod start_log;
pub mod store;
mod ticket_end;
pub mod watchdog;
pub mod wrap;
