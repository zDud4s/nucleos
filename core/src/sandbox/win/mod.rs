//! Windows sandbox primitives: the kill-on-close job object, the private desktop and the launch.
//!
//! Declared from `sandbox.rs` behind `#[cfg(windows)]`.
#![allow(dead_code)]

pub mod desktop;
pub mod job;
pub mod launch;
