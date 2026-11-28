//! Windows sandbox primitives: the kill-on-close job object and the private desktop.
//!
//! Declared from `sandbox.rs` behind `#[cfg(windows)]`. The launch part adds `pub mod launch;`.
#![allow(dead_code)]

pub mod desktop;
pub mod job;
