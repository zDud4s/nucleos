//! The project's shared context across machines: memory and decisions as an append-only log of
//! entries (`entries`), the files generated from them (`view`), the hand edits and the one-time
//! import of the files that predate the log (`drift`, `legacy`), and the central's own replication
//! log of them (`log`).

pub mod api;
pub mod drift;
pub mod entries;
pub mod legacy;
pub mod log;
pub mod view;
