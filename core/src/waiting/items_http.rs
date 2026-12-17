//! `GET /waiting/items`: everything that waits on the owner, as `{v:1, items}` sorted by `created_at`.

use axum::{Json, extract::State};

use super::build::build_items;
use super::item::WaitingItems;
use crate::state::AppState;

/// Builds every item from the live rows on each read; nothing is stored. Admin-only by
/// default-deny, like `/waiting/count`.
pub async fn get_waiting_items(State(state): State<AppState>) -> Json<WaitingItems> {
    Json(WaitingItems::new(build_items(&state.pool).await))
}
