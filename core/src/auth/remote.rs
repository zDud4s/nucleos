//! Remote-device authentication routes and their admission rule.
//!
//! The segment policy remains beside the other token policy in `auth.rs`. This module owns the
//! route exceptions, paired-device admission and request extension so that the auth middleware
//! does not also carry the remote protocol's mechanics.

use axum::http::Method;

use super::{
    ApiTokenLevel, CHAT_BROWSER_AGENT_ROUTE, REMOTE_ADMIN_SEGMENTS, REMOTE_ALLOWED_SEGMENTS,
    REMOTE_OWNER_SEGMENTS, Scope, Target, grants,
};

/// The header the remote gateway forwards a browser's session secret in. Never logged.
pub const DEVICE_SESSION_HEADER: &str = "x-nucleos-device-session";

/// What the gateway's key reaches on its own, with no device session: the pairing exchange, which
/// is the one call made before a browser has a session, and the three calls of the passkey
/// ceremony, which the gateway runs for an owner device (it names the device itself, from the
/// answer to `/remote/session`). A device session never reaches these: `remote` is not in any
/// segment list a device may use.
pub(super) const REMOTE_GATEWAY_ROUTES: &[(Method, &str)] = &[
    (Method::POST, "/remote/pair"),
    (Method::GET, "/remote/passkeys/{device}"),
    (Method::POST, "/remote/passkeys"),
    (Method::POST, "/remote/step-up"),
    (Method::GET, "/remote/step-up/ticket/{ticket}"),
    (Method::POST, "/remote/step-up/ticket/consume"),
];

/// Open to every paired device whatever its level: reading itself and logging out.
const REMOTE_SELF_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/remote/session"),
    (Method::POST, "/remote/logout"),
    (Method::POST, "/stepup/ticket"),
    (Method::GET, "/stepup/status"),
];

/// What a node daemon's device reaches, and nothing else: hello, the metric push, the rules, the
/// registry, the holder move (a node may only name its own machine there) and the context pull.
/// Not even
/// [`REMOTE_SELF_ROUTES`]: a node is a machine, not someone logged in.
pub const NODE_ROUTES: &[(Method, &str)] = &[
    (Method::POST, "/central/hello"),
    (Method::POST, "/central/ingest"),
    (Method::GET, "/central/rules"),
    (Method::GET, "/central/registry"),
    (Method::POST, "/central/holder/move"),
    (Method::GET, "/central/context"),
];

/// The two `/central` routes an owner device reaches (Ruling 10): taking a project over on the
/// daemon the owner is working on ("continue elsewhere"), and the folder its first-time clone
/// would go into. Both act only on the daemon they hit and reach no other machine. Every other
/// `/central` route stays with the control token and a node device: `central` is not in any segment
/// list a device may use, so this is the only way in.
pub(super) const REMOTE_OWNER_ROUTES: &[(Method, &str)] = &[
    (Method::POST, "/central/projects/{uid}/take"),
    (Method::GET, "/central/clone-default"),
];

/// Routes inside admin segments that no device reaches, whatever its level. `POST
/// /assistant/browser-agents` starts a browser on the host, the host-only surface the `browser`
/// deny covers (listing linked browser conversations, `GET`, stays open). `/email/incoming` and
/// `/email/cursor` are the email sidecar's ingestion surface, not a working surface: a device
/// reaching them could inject forged inbound mail into triage.
pub(super) const REMOTE_DEVICE_REFUSED_ROUTES: &[(Method, &str)] = &[
    (Method::POST, CHAT_BROWSER_AGENT_ROUTE),
    (Method::POST, "/email/incoming"),
    (Method::GET, "/email/cursor"),
];

/// What a request carried by a paired remote device may reach. Matched against the route template.
///
/// 1. [`REMOTE_SELF_ROUTES`] are open to every level.
/// 2. A first segment in [`REMOTE_ALLOWED_SEGMENTS`] is graded as the API token of the same level
///    (`grants`): read-only gets `READ_ONLY_ROUTES`, run-creating adds `RUN_CREATING_ROUTES`,
///    admin gets everything under the segment.
/// 3. A first segment in [`REMOTE_ADMIN_SEGMENTS`] is reachable only by an Admin device, graded as
///    the Admin token (owner decision 2026-10-29: the owner working from another machine).
/// 4. Anything else is refused, whatever the level: the hard-deny set in
///    `REMOTE_DENIED_SEGMENTS` (shutdown/update, machine settings and secrets, backups,
///    credential minting, sidecar control, messaging identity pairing, the remote owner surface,
///    host-only live browser pixels) and any unlisted family.
///
/// A few routes inside admin segments stay refused: see [`REMOTE_DEVICE_REFUSED_ROUTES`].
///
/// An owner device also reaches exactly [`REMOTE_OWNER_ROUTES`] under `central`, and nothing else
/// there.
///
/// `node` is a device of kind `node`: it reaches exactly [`NODE_ROUTES`], decided first and apart
/// from every other rule here.
///
/// `owner` is the owner device flag; it only counts at the Admin level. An owner device also
/// reaches [`REMOTE_OWNER_SEGMENTS`] and the routes in [`REMOTE_DEVICE_REFUSED_ROUTES`] (it is the
/// owner), graded as the Admin token. It never reaches a segment in none of the lists. The owner
/// branch comes before the allow-list grading and before the refused routes.
pub fn remote_device_permits(
    level: ApiTokenLevel,
    owner: bool,
    node: bool,
    method: &Method,
    route: &str,
) -> bool {
    if node {
        return NODE_ROUTES
            .iter()
            .any(|(allowed, pattern)| allowed == method && *pattern == route);
    }
    let owner = owner && level == ApiTokenLevel::Admin;
    // The gateway's own routes are the gateway's alone, whatever the device. The owner branch
    // below would otherwise open them (`remote` is an owner segment), and a stolen owner session
    // could then grant itself a step-up or enrol its own passkey.
    if REMOTE_GATEWAY_ROUTES
        .iter()
        .any(|(gateway, pattern)| gateway == method && *pattern == route)
    {
        return false;
    }
    if REMOTE_SELF_ROUTES
        .iter()
        .any(|(allowed, pattern)| allowed == method && *pattern == route)
    {
        return true;
    }
    if owner
        && REMOTE_OWNER_ROUTES
            .iter()
            .any(|(allowed, pattern)| allowed == method && *pattern == route)
    {
        return true;
    }
    let first = route
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    if owner && (REMOTE_OWNER_SEGMENTS.contains(&first) || REMOTE_ADMIN_SEGMENTS.contains(&first)) {
        return grants(
            &Scope::ApiToken(ApiTokenLevel::Admin),
            method,
            route,
            Target::Route,
        );
    }
    if REMOTE_DEVICE_REFUSED_ROUTES
        .iter()
        .any(|(refused, pattern)| refused == method && *pattern == route)
    {
        return false;
    }
    if REMOTE_ALLOWED_SEGMENTS.contains(&first) {
        return grants(&Scope::ApiToken(level), method, route, Target::Route);
    }
    if level == ApiTokenLevel::Admin && REMOTE_ADMIN_SEGMENTS.contains(&first) {
        return grants(
            &Scope::ApiToken(ApiTokenLevel::Admin),
            method,
            route,
            Target::Route,
        );
    }
    false
}

/// Request extension set when the caller is a paired remote device: which one. Handlers that need
/// to know (logout) read this instead of trusting a body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDevice {
    pub id: i64,
    /// The device id, as the central's handlers key on it (same value as `id`).
    pub device_id: i64,
    /// A node daemon's device (kind `node`): reaches only [`NODE_ROUTES`].
    pub node: bool,
    /// The machine a node device is bound to; `None` until `POST /central/hello` binds it.
    pub machine_id: Option<String>,
    /// An owner device (Admin level with the owner flag): see [`REMOTE_OWNER_SEGMENTS`].
    pub owner: bool,
    /// The session holds a live step-up (`remote_devices.stepup_until` in the future), read by
    /// `remote::authenticate` on this very request. Grave routes need it ([`crate::auth::GRAVE_ROUTES`])
    /// and so does a settings command-field change.
    pub stepped_up: bool,
}

#[cfg(test)]
mod node_tests {
    use super::*;

    #[test]
    fn a_node_device_reaches_only_the_node_routes() {
        assert!(NODE_ROUTES.contains(&(Method::POST, "/central/holder/move")));
        assert!(NODE_ROUTES.contains(&(Method::GET, "/central/context")));
        for (method, route) in NODE_ROUTES {
            assert!(
                remote_device_permits(ApiTokenLevel::ReadOnly, false, true, method, route),
                "{method} {route}"
            );
        }
        for (method, route) in [
            (Method::GET, "/projects"),
            (Method::GET, "/remote/session"),
            (Method::POST, "/runs"),
            (Method::POST, "/remote/pairing-codes"),
            (Method::PUT, "/central/role"),
        ] {
            assert!(
                !remote_device_permits(ApiTokenLevel::ReadOnly, false, true, &method, route),
                "{method} {route}"
            );
        }
    }

    #[test]
    fn a_browser_device_cannot_reach_the_node_routes() {
        for level in [
            ApiTokenLevel::ReadOnly,
            ApiTokenLevel::RunCreating,
            ApiTokenLevel::Admin,
        ] {
            for owner in [false, true] {
                for (method, route) in NODE_ROUTES {
                    assert!(
                        !remote_device_permits(level, owner, false, method, route),
                        "{level:?} owner={owner} {method} {route}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_owner_device_reaches_exactly_take_and_clone_default_under_central() {
        for (method, route) in REMOTE_OWNER_ROUTES {
            assert!(
                remote_device_permits(ApiTokenLevel::Admin, true, false, method, route),
                "{method} {route}"
            );
        }
        for (method, route) in [
            (Method::GET, "/central/projects/{uid}/take"),
            (Method::POST, "/central/clone-default"),
            (Method::POST, "/central/holder/move"),
            (Method::POST, "/central/ingest"),
            (Method::POST, "/central/hello"),
            (Method::GET, "/central/registry"),
            (Method::GET, "/central/context"),
            (Method::GET, "/central/rules"),
            (Method::PUT, "/central/role"),
            (Method::GET, "/central/role"),
            (Method::POST, "/central/join"),
            (Method::GET, "/central/machines"),
        ] {
            assert!(
                !remote_device_permits(ApiTokenLevel::Admin, true, false, &method, route),
                "{method} {route}"
            );
        }
    }

    #[test]
    fn a_node_device_still_reaches_only_node_routes() {
        for (method, route) in REMOTE_OWNER_ROUTES {
            for owner in [false, true] {
                assert!(
                    !remote_device_permits(ApiTokenLevel::Admin, owner, true, method, route),
                    "{method} {route} owner={owner}"
                );
            }
        }
    }

    #[test]
    fn a_non_owner_admin_device_is_still_refused_central() {
        for level in [
            ApiTokenLevel::ReadOnly,
            ApiTokenLevel::RunCreating,
            ApiTokenLevel::Admin,
        ] {
            for (method, route) in REMOTE_OWNER_ROUTES {
                assert!(
                    !remote_device_permits(level, false, false, method, route),
                    "{level:?} {method} {route}"
                );
            }
        }
        // The owner flag counts only at the Admin level.
        for level in [ApiTokenLevel::ReadOnly, ApiTokenLevel::RunCreating] {
            for (method, route) in REMOTE_OWNER_ROUTES {
                assert!(
                    !remote_device_permits(level, true, false, method, route),
                    "{level:?} owner {method} {route}"
                );
            }
        }
    }
}
