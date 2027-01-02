//! The project's shared context across machines: memory and decisions as an append-only log of
//! entries (`entries`), the files generated from them (`view`), the hand edits and the one-time
//! import of the files that predate the log (`drift`, `legacy`), and the central's own replication
//! log of them (`log`), and the state-dir files as append-only versions (`files`, `paths`). The
//! confirmed lessons of the brain travel the same way (`lessons`); `quality` keeps the text worth it.

pub mod api;
pub mod drift;
pub mod entries;
pub mod file_sync;
pub mod files;
pub mod legacy;
pub mod lessons;
pub mod log;
pub mod paths;
pub mod pull;
pub mod quality;
pub mod view;
