//! Routing `browser_open` / `browser_close` to the shell's embedded browser.
//!
//! Kept out of `browser.rs` for its size. The headless path stays the default: this only takes an
//! open when the platform supports embedding AND the shell holds a live registration for the
//! project, and every failure here returns `None` so the caller falls through to the headless path
//! unchanged. A session never migrates between the two.

use std::sync::atomic::Ordering;

use super::*;

impl BrowserRuntime {
    /// Whether this build can host an embedded browser: Windows (WebView2), or a test that forced it.
    pub fn embedded_supported(&self) -> bool {
        cfg!(windows) || self.embedded_forced.load(Ordering::Relaxed)
    }

    /// Test override for [`Self::embedded_supported`], so any OS can exercise the routing.
    #[cfg(any(test, feature = "testkit"))]
    pub fn force_embedded(&self, on: bool) {
        self.embedded_forced.store(on, Ordering::Relaxed);
    }
}

/// Try to open `ask.url` in the shell's embedded browser. `Some(row)` when the shell attached
/// within the registry's bound; `None` when embedding does not apply or did not happen (no
/// registration, timeout, redirect off the list, row update failed), and the caller then opens
/// headless on the same row. `placement` is the project's real one, the same value `prepare` used
/// (for the no-project scope, `no_project_placement()`). The registry is keyed by `ask.project_id`.
pub(super) async fn try_open(
    pool: &SqlitePool,
    runtime: &BrowserRuntime,
    row_id: i64,
    ask: Ask<'_>,
    sites: &Allowed,
    placement: &Placement,
) -> Option<SessionRow> {
    if !runtime.embedded_supported() || !runtime.embedded.has_live(ask.project_id) {
        return None;
    }
    let session = runtime
        .embedded
        .open(&runtime.client, ask.project_id, ask.url, placement)
        .await?;
    // The same redirect trap as the headless path: the fence refused a document that landed off the
    // list, so the shell's tab holds nothing. An embedded tab cannot be re-profiled, so it is closed
    // and the caller reopens through the headless path, which downgrades to a throwaway. The
    // no-project scope is a throwaway already, so there is nothing to downgrade it to.
    let after = browser_policy::decide(
        ask.url,
        &session.final_url,
        ask.surface,
        ask.requester,
        &sites.read,
    );
    if ask.project_id.is_some() && matches!(after.outcome, Outcome::Open(Profile::Ephemeral)) {
        runtime.embedded.queue_close(&session.id);
        if !session.closed {
            close_attached_target(runtime, &session.id).await;
        }
        return None;
    }
    // A refused adoption: the sidecar holds no session and leaves the target alone, since the tab is
    // the shell's. So the shell is asked to close it.
    if session.closed {
        runtime.embedded.queue_close(&session.id);
    }
    match finish_session(pool, row_id, placement, &session, ask.now).await {
        Ok(row) => Some(row),
        Err(error) => {
            tracing::warn!(%error, "could not record an embedded browser session");
            if !session.closed {
                runtime.embedded.queue_close(&session.id);
                close_attached_target(runtime, &session.id).await;
            }
            None
        }
    }
}

/// Best effort: drop the sidecar's attached target for a session the núcleo gave up on, so it does
/// not linger after the shell tab is closed.
async fn close_attached_target(runtime: &BrowserRuntime, sidecar_id: &str) {
    if let Err(error) = runtime.client.close(sidecar_id).await {
        tracing::warn!(%error, "could not close the sidecar target of a discarded embedded session");
    }
}

/// Ask the shell to bring an embedded session's tab to the front instead of handing the wheel
/// over. `false` when the session is not embedded (or the shell has no live registration), and the
/// caller goes through the ordinary wheel request.
pub(super) fn queue_focus(runtime: &BrowserRuntime, sidecar_id: &str) -> bool {
    runtime.embedded.is_embedded(sidecar_id) && runtime.embedded.queue_focus(sidecar_id)
}

/// Close an embedded session: queue the `close` request for the shell. `false` when the session is
/// not embedded, and the caller closes it through the sidecar as before.
pub(super) fn queue_close(runtime: &BrowserRuntime, sidecar_id: &str) -> bool {
    runtime.embedded.is_embedded(sidecar_id) && runtime.embedded.queue_close(sidecar_id)
}
