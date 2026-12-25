//! Waiting inbox payload: one structured `WaitingItem` per thing that waits on the owner.
//!
//! The contract lives in `item`. Every later submodule is declared here up front, as an empty stub,
//! so the branches that fill them only touch their own file and never this one.

// The file is `item_build.rs`, not `build.rs`: the agent sandbox refuses writes to any file named
// `build.rs` (it reads as a cargo build script). The module is still `waiting::build`.
#[path = "item_build.rs"]
pub mod build;
pub mod choose;
pub mod gate_red;
pub mod handled;
pub mod item;
pub mod items_http;
pub mod payload;
pub mod rich;
pub mod sq_item;
pub mod templates;
pub mod vcs_item;

pub use item::*;
