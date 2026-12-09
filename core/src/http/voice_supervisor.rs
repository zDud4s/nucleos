//! Voice as supervisor (`/voice/supervisor/*`): the routes, mounted from `relay.rs`.
//!
//! The handlers live in the library (`voice_supervisor::session`); only the turn needs a wrapper
//! here, because the route index (`route_index::render_prompt_block`) lives in this binary. Owner-
//! only by omission: these routes sit in no scope table in `auth.rs`.

use super::*;

use crate::voice_supervisor::session::{self, TurnRequest};
use crate::voice_supervisor::supervisor::TurnOutcome;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        // Entering mints the session's Admin token (kept in the daemon, never returned); leaving
        // revokes it.
        .route(
            "/voice/supervisor/session",
            post(session::post_session).delete(session::delete_session),
        )
        .route("/voice/supervisor/turn", post(post_turn))
}

/// One closed sentence: the hot set's prompt block is rendered here and handed to the loop.
async fn post_turn(
    State(state): State<AppState>,
    Json(req): Json<TurnRequest>,
) -> Result<Json<TurnOutcome>, (StatusCode, String)> {
    let hot_block = crate::route_index::render_prompt_block();
    session::turn(&state, req, &hot_block).await
}
