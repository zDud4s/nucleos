//! Windows sandbox primitives: the kill-on-close job object, the private desktop and the launch.
//!
//! Declared from `sandbox.rs` behind `#[cfg(windows)]`.
#![allow(dead_code)]

pub mod accounts;
pub mod acl;
pub mod desktop;
pub mod install;
pub mod job;
pub mod launch;
pub mod registry;
pub mod scan;
pub mod wfp;
pub mod winsta;
