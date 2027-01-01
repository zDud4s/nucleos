//! `nucleos-http`: the daemon's HTTP layer (`http.rs`, `http/**` and `route_index`), compiled as its
//! own crate (`core/crates/nucleos-http/Cargo.toml` points here).
//!
//! Split out of `nucleos-daemon` so an edit to a route recompiles this crate and the thin binary on
//! top of it, not the other way round. The glob imports below mirror `main.rs`, so every
//! `crate::state::...`-style path inside `http` names the same item it did when `http` was a module
//! of the binary. The daemon reaches the layer through the four items re-exported at the bottom.

// Same imports as `main.rs`: `http` reads them through `crate::`, which is why a glob that no
// non-test build names directly must stay.
#[allow(unused_imports)]
use nucleos_app::*;
#[allow(unused_imports)]
use nucleos_core::*;
// Both crates have a `channels`; the app's is the lib's plus ingest, media and commands, so name it
// explicitly or the two globs collide (this import also makes `crate::channels` in `http` resolve).
#[allow(unused_imports)]
use nucleos_app::channels;
// The same for `map`: the library's holds only `intent`, the app's is the whole map.
#[allow(unused_imports)]
use nucleos_app::map;

#[cfg(test)]
mod brain_measure;
mod http;
// Only `http` reads `route_index`.
mod route_index;

pub use http::{build_router, remember_home, shutdown_requested, spawn_exit_watchdog};
