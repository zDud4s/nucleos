use axum::{
    extract::{MatchedPath, Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use rand::RngExt;
use subtle::ConstantTimeEq;

use crate::state::AppState;

#[derive(Clone)]
pub struct Token(pub String);

/// 32 random alphanumerics, with no marker. Raw material only; credentials come from [`mint_secret`].
fn generate_token() -> String {
    rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

/// The marker every secret this daemon mints opens with, so `redact.rs` can recognise any key on
/// its own wherever it lands in a log.
pub const SECRET_PREFIX: &str = "nos_";

/// A fresh secret of one family: `nos_<kind>_<32 alnum>`.
///
/// The marker goes in the SECRET half, never in front of the whole key, so the `<id>.` /
/// `api:<name>.` / `team:<id>.` / `chat:<id>.` structure `resolve` splits on is untouched. The
/// stored value is exactly this string, so verification compares secrets with or without the prefix.
/// Keys minted before the prefix existed are stored bare and must keep resolving (see
/// `keys_minted_before_the_prefix_still_resolve`).
///
/// `kind` is a 2 to 8 letter lowercase family tag (`ctl`, `run`, `api`, ...), the shape
/// `redact::nucleos_secrets` looks for. It is never parsed back; it only tells a reader what leaked.
pub fn mint_secret(kind: &str) -> String {
    debug_assert!(
        (2..=8).contains(&kind.len()) && kind.bytes().all(|b| b.is_ascii_lowercase()),
        "secret kind {kind:?} must be 2-8 lowercase letters"
    );
    format!("{SECRET_PREFIX}{kind}_{}", generate_token())
}

/// Generates an RFC 9562 UUID version 4 without adding a second randomness dependency.
pub fn generate_uuid_v4() -> String {
    let mut bytes = rand::rng().random::<[u8; 16]>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

/// What a presented bearer token is allowed to reach.
///
/// A run with a Bash tool can read its own environment, so it must never hold the control key: a
/// gate is only a gate while what is behind it cannot be reached another way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The owner's key (the shell and the owner's own tools). Every route.
    ///
    /// No channel adapter or assistant turn is handed it: each gets a narrower key of its own.
    Control,
    /// One autonomous run's key. Dead the moment the run stops running, and good for exactly the
    /// seven run routes: the gate conversation about its own tool calls (ask, wait, report back),
    /// one finding for the next node of its job, verify plus ticket read-back on a worktree, and one
    /// workflow ledger record against that worktree.
    ///
    /// Everything else such a run wants to do goes through the gate; a run without an `--mcp-config`
    /// has no daemon tool to call in the first place.
    Run(i64),
    /// A sidecar's key, good for the routes that sidecar's pillar owns and nothing else.
    Service(Service),
    /// One team run's key, good for `TEAM_ROUTES` and dead once the run stops being live.
    ///
    /// Unlike `Service` (one row per NAME, shared by every seat) it names one run, because
    /// `read_team_file` must resolve WHICH folder. `String` because `team_runs.id` is TEXT.
    TeamRun(String),
    /// An orchestrator turn's key (`assistant:<chat>.<secret>`), good for `ASSISTANT_ROUTES` only.
    ///
    /// It replaces the control token in a turn's environment, so a compromised turn cannot approve
    /// a proposal, land, or touch the kill switch.
    Assistant,
    /// A durable caller key, limited to the access level chosen when it was minted.
    ApiToken(ApiTokenLevel),
}

/// The three durable API-key levels, named for what a holder may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiTokenLevel {
    ReadOnly,
    RunCreating,
    Admin,
}

impl ApiTokenLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::RunCreating => "run-creating",
            Self::Admin => "admin",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "read-only" => Some(Self::ReadOnly),
            "run-creating" => Some(Self::RunCreating),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// The first route a run token opens, and the reason a run token exists.
const HOOK_ROUTE: &str = "/hooks/pretooluse-decision";

/// The blocking wait for a person's answer when the gate says `asking` (the hook only waits five
/// seconds on `HOOK_ROUTE`, so the wait is its own route).
///
/// A run reaches only its own question: `hooks::wait_for_run` finds the ask by the run id the key
/// names, and a run has at most one tool call in flight.
const ASK_WAIT_ROUTE: &str = "/hooks/ask-wait";

/// The OUTCOME of the tool call the first two routes decided about, reported after the fact. Its
/// handler never returns a `Decision` and can never block anything.
const POSTTOOLUSE_ROUTE: &str = "/hooks/posttooluse";

/// The engine-neutral twin of `HOOK_ROUTE`: an engine adapter asks the node gate about one tool
/// call of its own run. Granted to a run key for exactly the reason `HOOK_ROUTE` is.
const NODE_GATE_ROUTE: &str = "/hooks/node-gate";

/// The engine-neutral twin of `POSTTOOLUSE_ROUTE`: the outcome of that same call, which also taints
/// the run when the call read third-party text. Never a decision.
const NODE_GATE_POST_ROUTE: &str = "/hooks/node-gate-post";

/// Waits for machine capacity AFTER the gate allowed the call. It never decides anything, and the
/// hook side fails open: a daemon that does not answer lets the command run.
const ADMIT_ROUTE: &str = "/hooks/admit";

/// The only knowledge route a run's key reaches; it writes a working-layer row in the caller's own
/// job and nothing else.
const FINDING_ROUTE: &str = "/knowledge/findings";

/// Run verification over a worktree, and read a ticket back. Both are POST so the literal-path rule
/// of `Scope::Run` covers them. The daemon, not this table, confines a run to its own worktree.
const VERIFY_ROUTE: &str = "/verify";
const VERIFY_STATUS_ROUTE: &str = "/verify/status";

/// File one workflow ledger record (the `record` tool), fenced to the run's own worktree by the
/// daemon; this table only lets the request in.
const WORKFLOW_RECORD_ROUTE: &str = "/workflow/records";

/// Append to the project's memory or decisions, or list them. The daemon resolves the project from
/// the run's own worktree.
const CONTEXT_ROUTE: &str = crate::central::context::api::CONTEXT_ROUTE;

/// The task-claim routes. The holder is the run itself, taken from this key's scope by the handler,
/// never from the body; this table only lets the request in. All POST, so the literal-path rule of
/// `Scope::Run` covers them.
const TASK_ROUTES: [&str; 6] = [
    "/tasks/list",
    "/tasks/claim",
    "/tasks/release",
    "/tasks/done",
    "/tasks/report",
    "/tasks/decline",
];

/// The email sidecar's whole daemon surface (`daemon/client.go` builds a URL in exactly these two
/// places). It parses MIME written by strangers, so a parsing bug's blast radius stays at "it can
/// tell the daemon about mail".
const EMAIL_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/email/cursor"),
    (Method::POST, "/email/incoming"),
];

/// The seven contract routes a messaging channel's own key may call. Never a prefix: `pairing`,
/// `identities` and `home` under the same stem are the owner's, so a wildcard grant would let an
/// adapter pair itself. `{channel}` matches any segment here; `channel_path_admits` then requires
/// it to be the key's own channel id.
const CHANNEL_ROUTES: &[(Method, &str)] = &[
    (Method::PUT, "/channels/{channel}/hello"),
    (Method::POST, "/channels/{channel}/events"),
    (Method::POST, "/channels/{channel}/media"),
    (Method::GET, "/channels/{channel}/media/{media_id}"),
    (Method::GET, "/channels/{channel}/outbox"),
    (Method::POST, "/channels/{channel}/outbox/{id}/ack"),
    (Method::POST, "/channels/{channel}/outbox/{id}/renew"),
];

/// PURE: whether the concrete request path belongs to the scope's own channel. For a channel key the
/// second segment must be exactly the channel id (no case folding, no decoding: `Telegram` and
/// `telegram%2e` are other channels); every other scope is not channel-bound and passes.
fn channel_path_admits(scope: &Scope, path: &str) -> bool {
    let Scope::Service(Service::Channel(id)) = scope else {
        return true;
    };
    let mut segments = path.trim_matches('/').split('/');
    segments.next() == Some("channels") && segments.next() == Some(*id)
}

/// Routes that expose state without changing it.
///
/// Deliberately not "every GET": adding a route must not silently disclose it to every read-only
/// key. Kill-switch and budget readouts stay administrative as a family, and token listing stays
/// administrative because it reveals durable credential metadata.
///
/// `GET /files/download` is here; the routes that CHANGE that folder (`POST /files/folder`,
/// `/files/upload`, `/files/move`, `DELETE /files`) are in no table, which leaves them to Admin and
/// the control token. Reading a filed file discloses what the attachments route already does, but the
/// folder may hold the only copy of an attachment.
///
/// The trash follows the write routes: `POST /files/restore` and `GET /files/trash` (the doorway to
/// it, listing what the owner discarded) are in no table either.
const READ_ONLY_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/status"),
    (Method::GET, "/routes/search"),
    (Method::GET, "/health/readout"),
    (Method::GET, "/backups"),
    (Method::GET, "/autopilot/state"),
    (Method::GET, "/projects"),
    // How much work fits and what is in flight; changes nothing.
    (Method::GET, "/concurrency"),
    // The host budget and the admission queue; changes nothing.
    (Method::GET, "/capacity"),
    // The same bytes `GET /runs/{id}` already hands a read-only key in `stdout`, only sooner.
    (Method::GET, "/runs/{id}/tail"),
    // The rules in force describe the fleet and change nothing. Asking for one is Admin's.
    (Method::GET, "/fleet/exclusions"),
    (Method::GET, "/fleet/exclusions/requests"),
    (Method::GET, "/projects/{id}/ls"),
    (Method::GET, "/projects/{id}/cat"),
    (Method::GET, "/projects/{id}/grep"),
    (Method::GET, "/projects/{id}/diff"),
    // `blame`, `log`, `branches` and `changed` are strictly less than `cat` and `diff`, which a
    // read-only key already has.
    //
    // `readings` is this project's own tallies; `worktree` returns a local path the holder can
    // already read through `cat?run=`. `ownership` is the write boundary, read: knowing it is not
    // permission to write.
    //
    // `map` and its GET sub-routes (`decisions`, `specs`, `silenced`, `orphan`) are derivable from
    // `cat`, `grep`, `blame` and `log`, so they grant nothing new. The POSTs (`map/extract`,
    // `map/decisions/{n}`, `map/stamps`, `map/triage`) are in NO table, which leaves them to Admin
    // and the control token: extracting and triage spend a model a read-only key never bought, and
    // a stamp is the owner's VERDICT, which an automated caller must not mint.
    //
    // The silenced pile must stay reachable to a key holding `map`; a `403` would filter it.
    (Method::GET, "/projects/{id}/readings"),
    // Trends over rows this key already reads (`/runs`, `/quota`): no secrets, nothing changed.
    (Method::GET, "/projects/{id}/analytics"),
    (Method::GET, "/analytics"),
    (Method::GET, "/analytics/quota"),
    // Pipeline and autopilot health: counts, ids, group names and shas over tables this key already
    // reads; no free text and no command output.
    (Method::GET, "/projects/{id}/analytics/pipeline"),
    (Method::GET, "/analytics/pipeline"),
    // The owner's development time: aggregates and findings with ids, counts and closed
    // vocabularies only, never prompt text, commands or file paths. Marking a finding
    // (`POST /analytics/devtime/findings/{key}/mark`) writes `devtime_feedback` and is in NO table;
    // nor is `POST /analytics/devtime/prices/refresh`, which rewrites `nucleos-models.yaml`.
    // One deliberate exception to "nothing changed": a devtime view that meets a model without a
    // price may start a background price refresh (`price_refresh::note_unpriced`): two GETs of
    // fixed public vendor pages and a rewrite of the price block. A read-only key can cause that
    // but not steer it: nothing from the request reaches the fetch or the file, it runs at most once
    // per `AUTO_RETRY_HOURS`, and `auto_refresh_prices: false` turns it off.
    (Method::GET, "/analytics/devtime"),
    (Method::GET, "/analytics/devtime/findings"),
    // Time and first-pass aggregates, and the tasks with their span timings and the owner's short
    // task labels. Correcting a task (`PUT` / `DELETE /analytics/devtime/tasks/{id}/overrides`)
    // writes `devtime_task_overrides` and is in NO table.
    (Method::GET, "/analytics/devtime/metrics"),
    (Method::GET, "/analytics/devtime/tasks"),
    (Method::GET, "/projects/{id}/analytics/devtime/metrics"),
    (Method::GET, "/projects/{id}/analytics/devtime/tasks"),
    // The promotion report per pair and the shadow decisions list, closed fields only. The verdict
    // mark and the promotion write `devtime_shadow` / `devtime_action_state` and are in NO table.
    (Method::GET, "/analytics/devtime/actions"),
    (Method::GET, "/analytics/devtime/actions/shadow"),
    (Method::GET, "/projects/{id}/analytics/devtime"),
    (Method::GET, "/projects/{id}/analytics/devtime/findings"),
    (Method::GET, "/projects/{id}/log"),
    (Method::GET, "/projects/{id}/branches"),
    (Method::GET, "/projects/{id}/blame"),
    (Method::GET, "/projects/{id}/changed"),
    (Method::GET, "/projects/{id}/worktree"),
    (Method::GET, "/projects/{id}/ownership"),
    (Method::GET, "/projects/{id}/map"),
    (Method::GET, "/projects/{id}/tests-map"),
    (Method::GET, "/projects/{id}/map/decisions"),
    (Method::GET, "/projects/{id}/map/specs"),
    // Source text, paths and lines `cat` and `grep` already return, plus the `root` `worktree` hands out.
    (Method::GET, "/projects/{id}/map/states"),
    (Method::GET, "/projects/{id}/map/silenced"),
    (Method::GET, "/projects/{id}/map/orphan"),
    // Names, paths and line numbers of files this key can already `cat`.
    (Method::GET, "/projects/{id}/map/flows"),
    (Method::GET, "/feed"),
    // The lines `/feed?scope=all` already hands this key, read as a window. Moving the read marker
    // is `POST /feed/seen`, in no table: a key that could mark everything read could hide what the
    // page surfaces.
    (Method::GET, "/feed/timeline"),
    (Method::GET, "/feed/seen"),
    (Method::GET, "/runs"),
    (Method::GET, "/presets"),
    (Method::GET, "/presets/{id}"),
    (Method::GET, "/runs/awaiting-approval"),
    (Method::GET, "/runs/{id}"),
    // An aggregate over rows `GET /runs` already lists.
    (Method::GET, "/route/report"),
    // A stop report reads rows that already happened and starts nothing, so a read-only grant is
    // safer than handing out Admin.
    (Method::GET, "/runs/{id}/stop"),
    // What a run changed, against its merge-base: the same files `GET /runs/{id}` points at.
    (Method::GET, "/runs/{id}/diff"),
    (Method::GET, "/runs/{id}/diff/file"),
    (Method::GET, "/jobs"),
    (Method::GET, "/jobs/{id}"),
    (Method::GET, "/proposals"),
    (Method::GET, "/shadow-decisions"),
    (Method::GET, "/scoreboard"),
    (Method::GET, "/email/cursor"),
    (Method::GET, "/email/queue"),
    (Method::GET, "/email/{id}"),
    (Method::GET, "/email/{id}/attachments/{position}"),
    (Method::GET, "/email/{id}/attachments"),
    (Method::GET, "/files"),
    (Method::GET, "/files/download"),
    (Method::GET, "/files/search"),
    // The archive of pages already fetched is local state and reaches no network.
    (Method::GET, "/web/pages"),
    (Method::GET, "/web/pages/{id}"),
    // One queued git operation's state; starts nothing and holds no repository.
    //
    // `GET /vcs/requests/{id}/wait` is deliberately NOT here: least privilege only. Polling `{id}`
    // already yields everything waiting would, so the grant adds no capability. Not argued as load.
    (Method::GET, "/vcs/requests"),
    (Method::GET, "/vcs/requests/{id}"),
    // Searching sends a query off this machine, but starts no run, holds no tools and returns titles
    // and URLs; refusing it would push callers to Admin, which CAN start runs.
    (Method::POST, "/web/search"),
];

/// The HTTP entry points that create a new run.
///
/// Deliberately absent, and must not be added:
/// - `POST /runs/{id}/message` and `POST /jobs/{id}/notes`: creating a run or job authorises the
///   prompt supplied at that moment, whereas steering or a note injects text into work that already
///   holds tools, past every check its creation went through. Admin's.
/// - `POST /email/send`: a message leaving under the mailbox owner's address is not something a
///   run-creating key ever bought, and it cannot be undone. `EMAIL_ROUTES` is the sharpest case: the
///   sidecar parses MIME written by strangers, so it must not hold the key to replying to them.
///   Admin's.
/// - `POST /web/read`: a read pulls a stranger's prose into this machine's store and index, so a
///   key naming any URL could plant text for somebody else to read. `POST /web/search` is listed
///   because it returns only titles and URLs. Admin's.
/// - `POST /vcs/requests`: a run-creating key buys work in a disposable worktree that a human
///   reviews; a queued merge makes work survive on a shared branch and cannot be undone, so it is a
///   sibling of `/email/send`, not of `/runs`. Admin's.
/// - `POST /github/requests`: the same answer, and this route IS the leaving the machine. Because
///   neither a read-only key nor a run can reach it, the read/act partition of its two tools can
///   rest on the parameter TYPES at the tool boundary rather than on the transport.
/// - `POST /assistant/message`: it buys an assistant turn, and the body names its own `origin`, so
///   `"shell"` buys a rooted turn with Bash and Write on this machine. No turn holds the control
///   token (`assistant::chat_key::turn_env`), but either kind reaches past what a run-creating key
///   bought. Admin's.
const RUN_CREATING_ROUTES: &[(Method, &str)] = &[
    (Method::POST, "/runs"),
    // `Scope::Run` must never reach this: each job starts runs, so a run that could start jobs
    // would be a self-replication machine that no recursion-blind brake counts.
    (Method::POST, "/jobs"),
    (Method::POST, "/webhooks/push"),
    (Method::POST, "/presets/{id}/run"),
    (Method::POST, "/email/triage"),
];

/// PURE: whether `scope` may perform `method` on `path`.
///
/// One table rather than a capability declared beside each route, so the boundary is auditable. A
/// new route is unreachable by a scoped key until someone adds it here on purpose.
///
/// Visible to the crate's tests so a module that ADDS routes can assert its own absence from a
/// scope's table; the boundary is still decided only here.
#[cfg_attr(test, allow(dead_code))]
pub fn permits(scope: &Scope, method: &Method, path: &str) -> bool {
    grants(scope, method, path, Target::Path)
}

/// PURE: whether `scope` may perform `method` on the route TEMPLATE axum actually dispatched to.
///
/// What the middleware asks; stricter than `permits`. A concrete path cannot tell
/// `/runs/awaiting-approval` (a route of its own) from `/runs/{id}` called with that id, so a key
/// holding `/runs/{id}` would reach it. In the template the router chose, a `{param}` in a table
/// matches only a `{param}` and a literal only the same literal.
pub fn permits_route(scope: &Scope, method: &Method, route: &str) -> bool {
    grants(scope, method, route, Target::Route)
}

/// What the string handed to `grants` is: a request path as a client sent it, or the template of
/// the route the router matched it to.
#[derive(Clone, Copy)]
enum Target {
    Path,
    Route,
}

fn grants(scope: &Scope, method: &Method, path: &str, target: Target) -> bool {
    let listed = |routes: &[(Method, &str)]| route_is_listed_as(routes, method, path, target);
    match scope {
        Scope::Control => true,
        Scope::Run(_) => {
            method == Method::POST
                && (path == HOOK_ROUTE
                    || path == ASK_WAIT_ROUTE
                    || path == POSTTOOLUSE_ROUTE
                    || path == NODE_GATE_ROUTE
                    || path == NODE_GATE_POST_ROUTE
                    || path == ADMIT_ROUTE
                    || path == FINDING_ROUTE
                    || path == VERIFY_ROUTE
                    || path == VERIFY_STATUS_ROUTE
                    || path == WORKFLOW_RECORD_ROUTE
                    || path == CONTEXT_ROUTE
                    || TASK_ROUTES.contains(&path))
        }
        Scope::Service(Service::Email) => listed(EMAIL_ROUTES),
        Scope::Service(Service::Council) => listed(COUNCIL_ROUTES),
        Scope::Service(Service::Channel(_)) => listed(CHANNEL_ROUTES),
        Scope::Service(Service::Remote) => listed(REMOTE_GATEWAY_ROUTES),
        Scope::TeamRun(_) => listed(TEAM_ROUTES),
        Scope::Assistant => listed(crate::sandbox::assistant_routes::ASSISTANT_ROUTES),
        Scope::ApiToken(ApiTokenLevel::ReadOnly) => listed(READ_ONLY_ROUTES),
        Scope::ApiToken(ApiTokenLevel::RunCreating) => {
            listed(READ_ONLY_ROUTES) || listed(RUN_CREATING_ROUTES)
        }
        Scope::ApiToken(ApiTokenLevel::Admin) => true,
    }
}

/// Whether a concrete path is listed. The tests' table assertions ask this, the loosest reading,
/// so an absence they assert holds under the stricter template reading as well.
#[cfg(any(test, feature = "testkit"))]
fn route_is_listed(routes: &[(Method, &str)], method: &Method, path: &str) -> bool {
    route_is_listed_as(routes, method, path, Target::Path)
}

fn route_is_listed_as(
    routes: &[(Method, &str)],
    method: &Method,
    path: &str,
    target: Target,
) -> bool {
    routes
        .iter()
        .any(|(allowed, pattern)| allowed == method && path_matches(pattern, path, target))
}

/// The ONLY first path segments a remote device may reach: what the phone UI calls. Everything else
/// is refused to read-only and run-creating devices; an Admin device additionally reaches
/// [`REMOTE_ADMIN_SEGMENTS`]. A new route family is closed to devices until added on purpose.
///
/// Within an allowed segment the device is still graded as the API token of its level, so a
/// read-only device never reaches a write even under `projects`.
const REMOTE_ALLOWED_SEGMENTS: &[&str] = &[
    "status",
    "health",
    "concurrency",
    "capacity",
    "autopilot",
    "projects",
    "runs",
    "jobs",
    "presets",
    "fleet",
    "feed",
    "analytics",
    "route",
    "proposals",
    "scoreboard",
    "shadow-decisions",
    "stepup",
    "vcs",
];

/// First path segments reachable ONLY by an Admin-level device (the owner working from another
/// machine): the families the desktop shell calls. Read-only and run-creating devices never reach
/// them. An explicit list, so a new route family stays closed until added here on purpose.
const REMOTE_ADMIN_SEGMENTS: &[&str] = &[
    "agents",
    "areas",
    "assistant",
    // No route is read-only or run-creating, and a future GET must not open it to lower levels.
    "backlog",
    // The owner's brain folders; owner (Control/Admin) only, except the assistant's `/brain/tree/*`
    // routes (reads, a proposing write and a lesson move).
    "brain",
    "calendar",
    // Read-only status/banner of the OS sandbox; no route changes the switch.
    "sandbox",
    "capture-requests",
    "contacts",
    "context-refs",
    "council",
    "decisions",
    "distill",
    "email",
    "engines",
    "files",
    "github",
    "home",
    "judge-resolutions",
    "judge-verdicts",
    "knowledge",
    "loadout",
    "notifications",
    // The diagrams' live feed and aggregates (`/ops/*`): the daemon's own state, admin only.
    "ops",
    "owner-notes",
    "pii",
    "quota",
    "settings",
    "specs",
    "team-actions",
    "team-runs",
    "team-triggers",
    "teams",
    "themes",
    "tree-decisions",
    "voice",
    "waiting",
    // Counts of the same owner waiting items as `waiting`.
    "needs-you",
    "web",
    // The machine-default mode of a workflow parameter, beside `settings`.
    "workflow-params",
    "workflows",
    "worktrees",
];

/// First path segments refused to every remote device whatever its level, written out so the
/// classification is total: the guard test fails on a route prefix in none of
/// [`REMOTE_ALLOWED_SEGMENTS`], [`REMOTE_ADMIN_SEGMENTS`] and this list. The hard-deny set is
/// host-only by nature (shutdown/update handshake, machine settings and secrets, backups,
/// credential minting, sidecar control, identity pairing, the remote owner surface including
/// `/remote/pair`, live browser pixels); the rest are families the shell never calls over the API.
/// `remote_device_permits` refuses these and anything unlisted alike. Only the guard test reads it,
/// since the gate itself is an allow-list.
#[cfg_attr(not(test), allow(dead_code))]
const REMOTE_DENIED_SEGMENTS: &[&str] = &[
    "admission",
    "api-tokens",
    "backup",
    "backups",
    "browser",
    "capture-digests",
    "central",
    "channels",
    "chats",
    "config",
    "conductor",
    "context",
    "cost",
    "daemon",
    "fs",
    "hooks",
    "journal",
    "machine",
    "models",
    "nodes",
    "pricing",
    "remote",
    "resources",
    "routes",
    "sidecars",
    "system",
    "tasks",
    "team-files",
    "team-notes",
    "team-pressure",
    "team-recruits",
    "team-reports",
    "trees",
    "v1",
    "verify",
    "webhooks",
    "workflow",
];

/// First path segments an OWNER device reaches on top of the Admin ones: what only the host did
/// (secrets, machine settings, backups, sidecars, shutdown handshake, pairing, device management,
/// API-token minting, the live browser). Each is also in [`REMOTE_DENIED_SEGMENTS`], which stays the
/// list for non-owner levels. The agent-only families are in neither list for an owner: an owner is
/// the person, never an agent. Graded as the Admin token.
const REMOTE_OWNER_SEGMENTS: &[&str] = &[
    "api-tokens",
    "backups",
    "backup",
    "config",
    "daemon",
    "fs",
    "sidecars",
    "system",
    "remote",
    "channels",
    "browser",
    "journal",
];

/// First path segments no device reaches at any level, owner included, each with the reason. With
/// [`REMOTE_OWNER_SEGMENTS`] they make up [`REMOTE_DENIED_SEGMENTS`] exactly (the guard test pins
/// that). `chats`, `routes` and `team-recruits` are listed because the shell never calls them over
/// the API. `tasks` is the agent claim board; a device takes no part in it.
#[cfg_attr(not(test), allow(dead_code))]
const REMOTE_AGENT_ONLY_SEGMENTS: &[(&str, &str)] = &[
    (
        "admission",
        "the admission gate agent sessions are checked against",
    ),
    (
        "capture-digests",
        "digests an agent session writes about its own capture",
    ),
    (
        "central",
        "the central role and node replication surface: the control token or a node device, plus an owner device on the two routes in `REMOTE_OWNER_ROUTES`",
    ),
    (
        "chats",
        "only a shell page route; the chat API is `assistant`",
    ),
    ("context", "context an agent session pulls for its own turn"),
    (
        "conductor",
        "liveness reports and resume control for agent sessions",
    ),
    (
        "cost",
        "tree-budget coordination and cache accounting for agent work",
    ),
    ("hooks", "the hook endpoints agent sessions call back into"),
    (
        "machine",
        "the daemon role is a control-token-only machine setting",
    ),
    (
        "models",
        "the model catalogue agent sessions pick from; the shell never calls it",
    ),
    ("nodes", "node registration of agent runtimes"),
    ("pricing", "price tables the host's cost accounting reads"),
    (
        "resources",
        "the disk-site ledger agent tools register their dirs in; machine paths, no shell page yet",
    ),
    ("routes", "the route index searched by agent sessions"),
    ("tasks", "the claim board agent sessions coordinate through"),
    ("team-files", "files agents of a team exchange"),
    ("team-notes", "notes agents of a team exchange"),
    ("team-pressure", "pressure signals between agents of a team"),
    (
        "team-recruits",
        "agent recruiting inside a team; the shell never calls it",
    ),
    ("team-reports", "reports agents of a team file"),
    (
        "trees",
        "node-tree RPC that agent sessions use to coordinate work",
    ),
    ("v1", "the agent-facing versioned API"),
    (
        "verify",
        "the verification endpoints an agent session calls",
    ),
    (
        "webhooks",
        "inbound webhooks from external services, not a device surface",
    ),
    (
        "workflow",
        "the workflow phase endpoints an agent session calls",
    ),
];

mod remote;
use remote::REMOTE_GATEWAY_ROUTES;
pub use remote::{DEVICE_SESSION_HEADER, RemoteDevice, remote_device_permits};
#[cfg(test)]
use remote::{REMOTE_DEVICE_REFUSED_ROUTES, REMOTE_OWNER_ROUTES};
mod grave;
pub use grave::{GRAVE_ROUTES, is_grave};
mod chat_door;
pub use chat_door::ChatBrowser;
mod scoped_routes;
use chat_door::{
    CHAT_BROWSER_AGENT_ROUTE, CHAT_BROWSER_BODY_LIMIT, CHAT_BROWSER_ROUTES, chat_browser_admits,
    chat_browser_agent_admits, owner_tab_admits, owner_tab_route,
};
use scoped_routes::{COUNCIL_ROUTES, TEAM_ROUTES};
mod tree_door;
use tree_door::{tree_route_id, tree_run_admits};
mod vcs_door;
use vcs_door::{VCS_DOOR_BODY_LIMIT, VCS_REQUESTS_ROUTE, VCS_TICKET_ROUTE, vcs_tree_run_admits};

fn is_param(segment: &str) -> bool {
    segment.starts_with('{') && segment.ends_with('}')
}

/// Segment by segment. Against a concrete path a `{param}` takes any non-empty value; against a
/// route template it takes only another `{param}`, so a literal sibling route never borrows the
/// grant of the parameterised one.
fn path_matches(pattern: &str, path: &str, target: Target) -> bool {
    let mut pattern = pattern.trim_matches('/').split('/');
    let mut actual = path.trim_matches('/').split('/');

    loop {
        match (pattern.next(), actual.next()) {
            (None, None) => return true,
            (Some(expected), Some(found))
                if expected == found
                    || (is_param(expected)
                        && match target {
                            Target::Path => !found.is_empty(),
                            Target::Route => is_param(found),
                        }) => {}
            _ => return false,
        }
    }
}

/// A run's key and the secret to store for it: `<run_id>.<secret>`.
///
/// The id travels in the token so the lookup is by primary key, which keeps the secret comparison
/// in Rust and constant-time instead of in SQLite's `=`.
pub fn mint_run_token(id: i64) -> (String, String) {
    let secret = mint_secret("run");
    (format!("{id}.{secret}"), secret)
}

/// A durable API key and the secret stored for it: `api:<name>.<secret>`.
pub fn mint_api_token(name: &str) -> (String, String) {
    let secret = mint_secret("api");
    (format!("api:{name}.{secret}"), secret)
}

/// Routes that sit in NO fixed scope table: (method, route template, tool name). A run key reaches
/// one only when the run's frozen loadout (`run_loadout`, written by the resolver) lists the tool;
/// a team key only for a node of its own team run, named by `RUN_ID_HEADER`, whose loadout lists
/// it. Every error fails closed, and `permits` stays pure: this door is decided in `require_token`
/// by `loadout_admits`, which reads the database.
const LOADOUT_ROUTES: &[(Method, &str, &str)] = &[
    (Method::POST, "/context/read", "read_context"),
    (Method::POST, "/loadout/tool-requests", "request_tool"),
    (Method::POST, "/web/read", "web_read"),
];

/// The tool a loadout-gated route stands for, matched against the route template the router chose.
fn loadout_tool_for(method: &Method, route: &str) -> Option<&'static str> {
    LOADOUT_ROUTES
        .iter()
        .find(|(allowed, pattern, _)| {
            allowed == method && path_matches(pattern, route, Target::Route)
        })
        .map(|(_, _, tool)| *tool)
}

/// Whether a key's frozen loadout admits a loadout-gated route. False for every other scope and
/// for every error: a caller that cannot prove it holds the tool does not hold it.
async fn loadout_admits(
    pool: &sqlx::SqlitePool,
    scope: &Scope,
    method: &Method,
    route: &str,
    headers: &axum::http::HeaderMap,
) -> bool {
    let Some(tool) = loadout_tool_for(method, route) else {
        return false;
    };
    match scope {
        Scope::Run(id) => crate::tool_loadout::run_lists_tool(pool, *id, tool)
            .await
            .unwrap_or(false),
        Scope::TeamRun(team_run_id) => {
            let Some(node) = headers
                .get(crate::daemon_client::RUN_ID_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<i64>().ok())
            else {
                return false;
            };
            let own: Result<Option<i64>, sqlx::Error> =
                sqlx::query_scalar("SELECT 1 FROM runs WHERE id = ? AND team_run_id = ?")
                    .bind(node)
                    .bind(team_run_id)
                    .fetch_optional(pool)
                    .await;
            if !matches!(own, Ok(Some(_))) {
                return false;
            }
            crate::tool_loadout::run_lists_tool(pool, node, tool)
                .await
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// A team run's key and the secret to store for it: `team:<team_run_id>.<secret>`.
///
/// `resolve` picks the table by prefix, and a bare TEXT team-run id would collide with the numeric
/// run branch or resolve nowhere.
pub fn mint_team_token(team_run_id: &str) -> (String, String) {
    let secret = mint_secret("team");
    (format!("team:{team_run_id}.{secret}"), secret)
}

/// A process the daemon launches and hands a key of its own, rather than the control token.
///
/// Each messaging channel's adapter, Telegram's included, gets a per-boot `Channel` key. It runs no
/// commands and originates no notifications: it relays through its own channel routes, and the core
/// does the rest.
///
/// `Council` is not a sidecar but belongs here: the enum lists "a subprocess of ours that must not
/// hold the controls", and a council seat is an agent CLI (up to eight at once) deciding what to
/// call next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Email,
    Council,
    /// A messaging channel's adapter, by its manifest id (`registry::by_id`). Its key opens only
    /// `CHANNEL_ROUTES` under its own `/channels/<id>/`.
    Channel(&'static str),
    /// The remote-access gateway sidecar. On its own it opens only `REMOTE_GATEWAY_ROUTES`; paired
    /// with a valid `X-Nucleos-Device-Session` header the middleware swaps in the device's level.
    Remote,
}

impl Service {
    /// The `service_tokens.name` this is stored under, and the prefix in its key. Never numeric, so
    /// it cannot be confused with a run id.
    fn name(self) -> &'static str {
        match self {
            Service::Email => "email",
            Service::Council => "council",
            Service::Channel(id) => id,
            Service::Remote => "remote",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "email" => Some(Service::Email),
            "council" => Some(Service::Council),
            "remote" => Some(Service::Remote),
            other => crate::channels::registry::by_id(other).map(|m| Service::Channel(m.id)),
        }
    }
}

/// Mints a sidecar's key and stores it, replacing any previous one. Returns what goes in the
/// sidecar's environment. Call before spawning: a key stored afterwards would 401.
pub async fn mint_service_token(
    pool: &sqlx::SqlitePool,
    service: Service,
) -> Result<String, sqlx::Error> {
    let secret = mint_secret("svc");
    sqlx::query("INSERT OR REPLACE INTO service_tokens (name, token) VALUES (?, ?)")
        .bind(service.name())
        .bind(&secret)
        .execute(pool)
        .await?;
    Ok(format!("{}.{secret}", service.name()))
}

/// Mints a conversation's key and stores it, retiring the previous one.
///
/// Stored (unlike `mint_run_token`) because a conversation outlives its turn rows. Call before
/// spawning the CLI: a key stored afterwards would 401 the first gate call.
pub async fn mint_chat_token(
    pool: &sqlx::SqlitePool,
    chat_id: &str,
) -> Result<String, sqlx::Error> {
    let secret = mint_secret("chat");
    sqlx::query("INSERT OR REPLACE INTO chat_tokens (chat_id, token) VALUES (?, ?)")
        .bind(chat_id)
        .bind(&secret)
        .execute(pool)
        .await?;
    Ok(format!("chat:{chat_id}.{secret}"))
}

/// [`try_resolve`] with a database failure folded into "authenticates nothing".
#[cfg(test)]
async fn resolve(state: &AppState, presented: &str) -> Option<Scope> {
    try_resolve(state, presented).await.ok().flatten()
}

/// Resolves a presented bearer to a scope: `Ok(None)` if it authenticates nothing, `Err` if the
/// database could not be asked. A mismatch is a refusal, while a locked pool says nothing about the
/// key, and a 401 would make a run's hook treat a valid key as revoked.
async fn try_resolve(state: &AppState, presented: &str) -> Result<Option<Scope>, sqlx::Error> {
    // Constant-time compare: `==` short-circuits at the first differing byte, leaking the secret
    // one byte at a time. `ct_eq` only short-circuits on length, which is not the secret.
    if bool::from(presented.as_bytes().ct_eq(state.token.0.as_bytes())) {
        return Ok(Some(Scope::Control));
    }

    // Read whole, before the split every other family shares, and split from the RIGHT: the others
    // split at the FIRST dot, which is unsafe for a conversation id (a dotted one would silently
    // become somebody else's lookup). The secret never holds a dot, so the last one is always the
    // separator. `assistant:` shares the conversation's stored secret with `chat:`.
    let assistant = presented.starts_with("assistant:");
    if let Some(rest) = presented
        .strip_prefix("chat:")
        .or_else(|| presented.strip_prefix("assistant:"))
    {
        let Some((chat_id, secret)) = rest.rsplit_once('.') else {
            return Ok(None);
        };
        let stored: Option<String> =
            sqlx::query_scalar("SELECT token FROM chat_tokens WHERE chat_id = ?")
                .bind(chat_id)
                .fetch_optional(&state.pool)
                .await?;
        // The secret first, the conversation's state only after it matches: otherwise a caller with
        // no secret could learn whether the conversation is busy from the refusal's timing.
        if !stored.is_some_and(|s| bool::from(secret.as_bytes().ct_eq(s.as_bytes()))) {
            return Ok(None);
        }
        if assistant {
            return Ok(Some(Scope::Assistant));
        }
        // Resolved when presented, not when minted: a CLI kept alive across turns gets its
        // environment once at spawn, so a key naming its spawning turn would misattribute later
        // turns and never die.
        //
        // A running turn first. Otherwise the newest live task's launcher, and only while a live
        // process of THIS chat served it: a `running` row can outlive the process that held the
        // task. Between turns with no live task, nothing. Every refusal is `Ok(None)`; only a failed
        // query is an `Err`.
        let running = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM runs WHERE chat_id = ? AND status = 'running' ORDER BY id DESC LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&state.pool)
        .await?;
        if let Some(turn) = running {
            return Ok(Some(Scope::Run(turn)));
        }
        let launchers = sqlx::query_scalar::<_, i64>(
            "SELECT DISTINCT t.launched_by_run_id FROM chat_tasks t
               JOIN runs r ON r.id = t.launched_by_run_id AND r.chat_id = t.chat_id
              WHERE t.chat_id = ? AND t.status = 'running'
              ORDER BY t.launched_by_run_id DESC",
        )
        .bind(chat_id)
        .fetch_all(&state.pool)
        .await?;
        return Ok(launchers
            .into_iter()
            .find(|&launcher| crate::assistant_types::live_process_served(chat_id, launcher))
            .map(Scope::Run));
    }

    let Some((prefix, secret)) = presented.split_once('.') else {
        return Ok(None);
    };

    // `api:<name>` contains a colon, so it can collide with neither a run's integer prefix nor a
    // service name.
    if let Some(name) = prefix.strip_prefix("api:") {
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT token, access_level FROM api_tokens WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&state.pool)
        .await?;
        let Some((stored, level)) = row else {
            return Ok(None);
        };
        let Some(level) = ApiTokenLevel::from_str(&level) else {
            return Ok(None);
        };
        return Ok(bool::from(secret.as_bytes().ct_eq(stored.as_bytes()))
            .then_some(Scope::ApiToken(level)));
    }

    // `team:<id>` has a colon for the same reason, and its TEXT id would otherwise read as a
    // service name or fail the integer parse below.
    if let Some(team_run_id) = prefix.strip_prefix("team:") {
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT token, state FROM team_runs WHERE id = ?",
        )
        .bind(team_run_id)
        .fetch_optional(&state.pool)
        .await?;
        let Some((stored, run_state)) = row else {
            return Ok(None);
        };

        // A team token dies with its run (as the run branch below), all the more as it lives for
        // hours across many subprocesses.
        if !crate::team::is_live(&run_state) {
            return Ok(None);
        }
        return Ok(bool::from(secret.as_bytes().ct_eq(stored.as_bytes()))
            .then_some(Scope::TeamRun(team_run_id.to_owned())));
    }

    // A service name never parses as an integer and a run id always does, so the prefix picks the
    // table.
    if let Some(service) = Service::from_name(prefix) {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT token FROM service_tokens WHERE name = ?")
                .bind(prefix)
                .fetch_optional(&state.pool)
                .await?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        return Ok(bool::from(secret.as_bytes().ct_eq(stored.as_bytes()))
            .then_some(Scope::Service(service)));
    }

    let Ok(id) = prefix.parse::<i64>() else {
        return Ok(None);
    };
    let row = sqlx::query_as::<_, (Option<String>, String)>(
        "SELECT token, status FROM runs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((stored, status)) = row else {
        return Ok(None);
    };

    // A run token dies with its run: a finished run's environment (in a log, crash dump or
    // surviving child process) must not stay a working key.
    if status != "running" {
        return Ok(None);
    }
    // `None` (orchestrator turns, legacy rows) has no stored secret, so it authenticates nothing.
    let Some(stored) = stored else {
        return Ok(None);
    };
    Ok(bool::from(secret.as_bytes().ct_eq(stored.as_bytes())).then_some(Scope::Run(id)))
}

pub async fn require_token(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();

    // A failed lookup is 503, not 401: the key may be perfectly valid, and a run's hook reads 401
    // as "this key is refused" and blocks the tool call. 503 tells it to try again. The error is
    // logged; the presented key never is.
    let mut scope = match try_resolve(&state, &presented).await {
        Ok(Some(scope)) => scope,
        Ok(None) => return Err(StatusCode::UNAUTHORIZED),
        Err(error) => {
            tracing::warn!(%error, "could not resolve a bearer token: the database failed");
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    // The remote gateway's device-session branch. The header is read ONLY for the gateway's own
    // key: for every other credential it is ignored, so it can neither downgrade the control token
    // nor upgrade anything. The row is re-read on every request, so a revocation applies on the very
    // next one. Every refusal is the same 401 body, and the header value is never logged.
    let mut device: Option<RemoteDevice> = None;
    if scope == Scope::Service(Service::Remote)
        && let Some(presented_session) = req.headers().get(DEVICE_SESSION_HEADER)
    {
        let session_invalid = || {
            (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({ "refusal": "session_invalid" })),
            )
                .into_response()
        };
        let Some(secret) = presented_session.to_str().ok() else {
            return Ok(session_invalid());
        };
        match crate::remote::authenticate(&state.pool, secret, chrono::Utc::now()).await {
            Ok(found) => {
                scope = Scope::ApiToken(found.level);
                device = Some(RemoteDevice {
                    id: found.id,
                    device_id: found.id,
                    node: found.kind == crate::remote::KIND_NODE,
                    machine_id: found.machine_id.clone(),
                    owner: found.owner,
                    stepped_up: found.stepped_up,
                });
            }
            Err(_) => return Ok(session_invalid()),
        }
    }

    // 403 rather than 401: the caller authenticated but is not allowed here. Warned, because a run
    // reaching for a control route is what this scope exists to stop. Graded against the route the
    // router chose (see `permits_route`); a request that matched no route falls back to its path.
    let mut allowed = match (req.extensions().get::<MatchedPath>(), &device) {
        // A paired device is graded by its own function: the deny list sits in front of `grants`.
        (Some(matched), Some(found)) => match &scope {
            Scope::ApiToken(level) => remote_device_permits(
                *level,
                found.owner,
                found.node,
                req.method(),
                matched.as_str(),
            ),
            _ => false,
        },
        (None, Some(found)) => match &scope {
            Scope::ApiToken(level) => remote_device_permits(
                *level,
                found.owner,
                found.node,
                req.method(),
                req.uri().path(),
            ),
            _ => false,
        },
        (Some(matched), None) => permits_route(&scope, req.method(), matched.as_str()),
        (None, None) => permits(&scope, req.method(), req.uri().path()),
    };
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_owned());
    // The loadout door: only for a matched route, and only when the fixed tables said no.
    if !allowed
        && device.is_none()
        && let Some(matched) = route.as_deref()
    {
        allowed = loadout_admits(&state.pool, &scope, req.method(), matched, req.headers()).await;
    }
    // The tree-run door: an autonomous tree run's key on its own tree's branch_start, status and
    // cost reads and on its own node's update and close, decided by the run's `work_nodes` binding.
    if !allowed
        && device.is_none()
        && let Some(matched) = route.as_deref()
    {
        allowed =
            tree_run_admits(&state.pool, &scope, req.method(), matched, req.uri().path()).await;
    }
    // The tree-run vcs door: a tree node's run key queues a merge of its own branch and reads its
    // own tickets. `POST /vcs/requests` is decided by the body, so it is read and put back.
    if !allowed
        && device.is_none()
        && matches!(scope, Scope::Run(_))
        && route
            .as_deref()
            .is_some_and(|r| r == VCS_REQUESTS_ROUTE || r == VCS_TICKET_ROUTE)
    {
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, VCS_DOOR_BODY_LIMIT).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(?scope, %error, "refused a vcs request whose body could not be read");
                return Err(StatusCode::FORBIDDEN);
            }
        };
        allowed = vcs_tree_run_admits(
            &state.pool,
            &scope,
            &parts.method,
            route.as_deref().unwrap_or_default(),
            parts.uri.path(),
            &bytes,
        )
        .await;
        req = Request::from_parts(parts, axum::body::Body::from(bytes));
    }
    // The chat-browser door: a chat turn's run key on the session routes, for its own sessions.
    if !allowed
        && matches!(scope, Scope::Run(_))
        && req.method() == Method::POST
        && route
            .as_deref()
            .is_some_and(|r| CHAT_BROWSER_ROUTES.contains(&r))
    {
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, CHAT_BROWSER_BODY_LIMIT).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(?scope, %error, "refused a browser request whose body could not be read");
                return Err(StatusCode::FORBIDDEN);
            }
        };
        let turn = chat_browser_admits(
            &state.pool,
            &scope,
            route.as_deref().unwrap_or_default(),
            &bytes,
        )
        .await;
        req = Request::from_parts(parts, axum::body::Body::from(bytes));
        if let Some(turn) = turn {
            allowed = true;
            req.extensions_mut().insert(turn);
        }
    }
    // The owner-tab door: a run key that speaks for a conversation or a tree node, on the routes
    // that lend it the owner's tabs bound to it.
    if !allowed
        && device.is_none()
        && matches!(scope, Scope::Run(_))
        && route
            .as_deref()
            .is_some_and(|r| owner_tab_route(r, req.method() == Method::POST))
        && owner_tab_admits(&state.pool, &scope).await
    {
        allowed = true;
    }
    // The browser-agents door: a chat turn's conversation key may start a linked browser agent.
    // A paired device never uses it: the door is for a chat turn's own key, not a browser session.
    if !allowed
        && device.is_none()
        && req.method() == Method::POST
        && route.as_deref() == Some(CHAT_BROWSER_AGENT_ROUTE)
        && chat_browser_agent_admits(&state.pool, &presented, &scope).await
    {
        allowed = true;
    }
    // Cross-channel isolation: a channel key reaches only its own `/channels/<id>/` routes. This
    // 403 carries a body so a misconfigured adapter can tell it from a missing grant.
    if allowed && !channel_path_admits(&scope, req.uri().path()) {
        tracing::warn!(
            ?scope,
            method = %req.method(),
            path = %req.uri().path(),
            "refused a channel key on another channel's path"
        );
        return Ok((
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": "channel_mismatch" })),
        )
            .into_response());
    }
    if !allowed {
        tracing::warn!(
            ?scope,
            method = %req.method(),
            path = %req.uri().path(),
            "refused a request outside the caller's scope"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    // A grave action needs a live step-up from the device. Only a device is asked: every other
    // caller has `device == None` and passes untouched. Graded after the reach check, so a route
    // the device may not reach at all stays a bodiless 403.
    if let Some(found) = &device
        && !found.stepped_up
        && is_grave(
            req.method(),
            route.as_deref().unwrap_or_else(|| req.uri().path()),
        )
    {
        tracing::warn!(
            device = found.id,
            method = %req.method(),
            path = %req.uri().path(),
            "refused a grave action without a fresh step-up"
        );
        return Ok((
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "refusal": "step_up_required" })),
        )
            .into_response());
    }

    // Any admitted request of a channel key is a sign of life for that adapter; refusals never
    // reach this line.
    if let Scope::Service(Service::Channel(id)) = &scope {
        state.channels.presence.touch_poll(id, chrono::Utc::now());
    }

    // Handlers that care WHICH run is calling read this rather than believing the request body;
    // `hooks::pretooluse_decision` is the one that does.
    if let Some(device) = device {
        req.extensions_mut().insert(device);
    }
    req.extensions_mut().insert(scope);
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::runner::FakeCommandRunner;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::routing::{get, post};
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn generated_uuid_v4_has_the_required_format_version_and_variant() {
        let uuid = generate_uuid_v4();
        let bytes = uuid.as_bytes();

        assert_eq!(uuid.len(), 36);
        assert!(uuid.is_ascii());
        assert!(
            [8, 13, 18, 23]
                .into_iter()
                .all(|index| bytes[index] == b'-')
        );
        assert!(
            bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
        );
        assert_eq!(bytes[14], b'4');
        assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
        assert_eq!(uuid, uuid.to_ascii_lowercase());
    }

    async fn test_state(token: &str) -> AppState {
        let pool = crate::testdb::fresh_pool().await;
        AppState {
            startup_config: Default::default(),
            token: Token(token.to_string()),
            pool,
            channels: Default::default(),
            runner: Arc::new(FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            run_handles: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_messages: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            email: std::sync::Arc::new(crate::state::EmailRuntime::default()),
            voice: std::sync::Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: std::sync::Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: std::sync::Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: std::sync::Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: std::sync::Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: std::sync::Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: std::sync::Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    fn protected_router(state: AppState) -> Router {
        Router::new()
            .route("/secret", get(|| async { "top secret" }))
            .route("/status", get(|| async {}))
            .route("/health/readout", get(|| async {}))
            .route("/backup", post(|| async {}))
            .route("/backups", get(|| async {}))
            .route("/backups/{name}/restore", post(|| async {}))
            .route("/system/storage/compact", post(|| async {}))
            .route("/autopilot/state", get(|| async {}).post(|| async {}))
            .route("/autopilot/kill", get(|| async {}).post(|| async {}))
            .route("/autopilot/budget", get(|| async {}).post(|| async {}))
            .route("/models/latest", get(|| async {}))
            .route("/projects", get(|| async {}))
            .route("/projects/{id}/cat", get(|| async {}))
            .route("/feed", get(|| async {}))
            .route("/runs", get(|| async {}).post(|| async {}))
            .route("/runs/{id}", get(|| async {}))
            .route("/route/report", get(|| async {}))
            // Stand-in routes: these tests are about who may reach a path.
            .route("/runs/{id}/stop", get(|| async {}))
            .route("/jobs", get(|| async {}).post(|| async {}))
            .route("/webhooks/push", post(|| async {}))
            .route("/presets", get(|| async {}).post(|| async {}))
            .route("/presets/{id}/run", post(|| async {}))
            .route("/assistant/message", post(|| async {}))
            // Literal siblings of `/runs/{id}`, mounted so the "no inherited grant" tests are
            // answered by `require_token`, not by the router.
            .route("/assistant/chats", get(|| async {}))
            .route("/assistant/search", get(|| async {}))
            .route("/assistant/ide-sessions", get(|| async {}))
            .route("/runs/awaiting-approval", get(|| async {}))
            .route("/proposals", get(|| async {}))
            .route("/fleet/live", get(|| async {}))
            .route("/fleet/nodes/{id}/transcript", get(|| async {}))
            .route(
                "/fleet/pins/{root_id}",
                post(|| async {}).delete(|| async {}),
            )
            .route(HOOK_ROUTE, post(|| async { "decided" }))
            .route(ASK_WAIT_ROUTE, post(|| async { "waited" }))
            .route(POSTTOOLUSE_ROUTE, post(|| async { "recorded" }))
            .route(NODE_GATE_ROUTE, post(|| async { "gated" }))
            .route(NODE_GATE_POST_ROUTE, post(|| async { "gated-post" }))
            .route(FINDING_ROUTE, post(|| async { "noted" }))
            .route("/proposals/{id}/approve", post(|| async {}))
            .route("/worktrees/{run_id}/release", post(|| async {}))
            // Graded differently: reading a ticket or the queue is a read, submitting is not, and
            // waiting is refused for holding the connection.
            .route("/vcs/requests", get(|| async {}).post(|| async {}))
            .route("/vcs/requests/{id}", get(|| async {}))
            .route("/vcs/requests/{id}/wait", get(|| async {}))
            .route("/vcs/requests/{id}/approve", post(|| async {}))
            .route("/vcs/requests/{id}/refuse", post(|| async {}))
            .route("/vcs/requests/{id}/cancel", post(|| async {}))
            .route("/shadow-decisions", get(|| async {}))
            .route("/shadow-decisions/{id}/verdict", post(|| async {}))
            .route("/scoreboard", get(|| async {}))
            .route("/email/cursor", get(|| async { "" }).post(|| async { "" }))
            .route("/email/incoming", post(|| async { "" }))
            .route("/email/triage", post(|| async {}))
            .route("/email/{id}/attachments", get(|| async {}))
            // `/email/{id}` sits beside `/email/{id}/attachments` on purpose: a scope holding the
            // shorter pattern must not inherit the longer one.
            .route("/email/queue", get(|| async {}))
            .route("/email/{id}", get(|| async {}))
            .route("/email/send", post(|| async {}))
            .route("/web/search", post(|| async {}))
            .route("/web/read", post(|| async {}))
            .route("/loadout/tool-requests", post(|| async {}))
            // Mounted so the tree-run door's refusals are not 404s.
            .route("/trees", post(|| async {}))
            .route("/trees/{id}/branch_start", post(|| async {}))
            .route("/trees/overview", get(|| async {}))
            .route("/trees/queue", get(|| async {}))
            .route("/trees/{id}/queue_move", post(|| async {}))
            .route("/trees/{id}", get(|| async {}))
            .route("/trees/{id}/cost", get(|| async {}))
            .route("/trees/{id}/diff", get(|| async {}))
            .route("/trees/{id}/context-fit", get(|| async {}))
            .route("/nodes", post(|| async {}))
            .route("/nodes/active", get(|| async {}))
            .route("/nodes/{id}", axum::routing::patch(|| async {}))
            .route("/nodes/{id}/close", post(|| async {}))
            // A stand-in: the door is decided by the run's `run_loadout` row, not by a scope table.
            .route("/context/read", post(|| async {}))
            .route("/team-files/read", post(|| async {}))
            // Both methods, so a department's POST-yes/LIST-no is answered by `permits`.
            .route("/team-actions", post(|| async {}).get(|| async {}))
            .route("/team-notes", post(|| async {}))
            .route("/team-reports", post(|| async {}))
            .route("/team-recruits", post(|| async {}).get(|| async {}))
            .route("/files", get(|| async {}).delete(|| async {}))
            .route("/files/folder", post(|| async {}))
            .route("/files/download", get(|| async {}))
            .route("/files/search", get(|| async {}))
            .route("/files/upload", post(|| async {}))
            .route("/files/move", post(|| async {}))
            .route("/files/trash", get(|| async {}))
            .route("/files/restore", post(|| async {}))
            .route("/api-tokens", get(|| async {}).post(|| async {}))
            .route("/api-tokens/{name}", axum::routing::delete(|| async {}))
            // Mounted so refusals are not 404s that never reached the classifier.
            .route("/browser/open", post(|| async {}))
            .route("/browser/act", post(|| async {}))
            .route("/browser/look", post(|| async {}))
            .route("/browser/revoke", post(|| async {}))
            .route("/browser/forget", post(|| async {}))
            .route("/browser/handoff", post(|| async {}))
            .route("/browser/return", post(|| async {}))
            .route("/browser/keep", post(|| async {}))
            .route("/browser/sessions", get(|| async {}))
            .route("/browser/readonly", post(|| async {}))
            .route("/browser/sites/{project_id}", get(|| async {}))
            .route("/browser/writes/{project_id}", get(|| async {}))
            .route("/browser/embedded/prepare", post(|| async {}))
            .route("/browser/embedded/register", post(|| async {}))
            .route(
                "/browser/embedded/tabs/{tab}/bind",
                post(|| async {}).delete(|| async {}),
            )
            .route("/browser/embedded/requests", get(|| async {}))
            .route("/browser/embedded/requests/{id}/ack", post(|| async {}))
            .route("/browser/embedded/sessions/{id}/closed", post(|| async {}))
            .route("/browser/embedded/sessions/{id}/owner", post(|| async {}))
            // The remote owner surface plus the owner-only families, so refusals are not 404s.
            .route("/remote/pair", post(|| async {}))
            .route("/remote/session", get(|| async {}))
            .route("/remote/logout", post(|| async {}))
            .route("/remote/pairing-codes", post(|| async {}))
            .route("/remote/devices", get(|| async {}))
            .route("/remote/devices/{id}", axum::routing::delete(|| async {}))
            .route("/remote/step-up/ticket/consume", post(|| async {}))
            .route("/daemon/shutdown", post(|| async {}))
            .route("/system/shutdown", post(|| async {}))
            .route("/config/secrets", get(|| async {}))
            .route("/config/secrets/{key}", axum::routing::delete(|| async {}))
            .route("/sidecars/{name}/restart", post(|| async {}))
            .route("/channels/{channel}/pairing", post(|| async {}))
            .route("/browser/sessions/{id}/live", get(|| async {}))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_token,
            ))
            .with_state(state)
    }

    /// A run in the state a real one is in when its CLI calls the gate: `running`, with its minted
    /// secret stored. Returns what the CLI would find in `NUCLEOS_DAEMON_TOKEN`.
    async fn running_run_with_token(state: &AppState) -> (i64, String) {
        let id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'worktree', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let (token, secret) = mint_run_token(id);
        sqlx::query("UPDATE runs SET token = ? WHERE id = ?")
            .bind(&secret)
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        (id, token)
    }

    /// A live team run with its whole agent, team, run chain written out (even though foreign keys
    /// are off here). Returns what a specialist's CLI would find in its environment.
    async fn live_team_run_with_token(state: &AppState, id: &str) -> String {
        sqlx::query(
            "INSERT OR IGNORE INTO agents
                 (id, name, speciality, prompt, engine, model, capabilities, created_at, updated_at)
             VALUES ('director', 'Director', 'plans', 'p', 'claude', NULL, '[\"mcp.nucleos\"]',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO teams
                 (id, name, mission, director_agent_id, max_rounds, max_parallel, budget_usd,
                  created_at, updated_at)
             VALUES ('marketing', 'Marketing', 'sell', 'director', 3, 2, NULL,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let (token, secret) = mint_team_token(id);
        sqlx::query(
            "INSERT INTO team_runs
                 (id, team_id, request, workspace, token, state, created_at, updated_at)
             VALUES (?, 'marketing', 'write the launch post', ?, ?, 'working',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(id)
        .bind(format!("teams/marketing/{id}"))
        .bind(&secret)
        .execute(&state.pool)
        .await
        .unwrap();
        token
    }

    async fn stored_api_token(state: &AppState, name: &str, level: ApiTokenLevel) -> String {
        let (token, secret) = mint_api_token(name);
        sqlx::query(
            "INSERT INTO api_tokens (name, token, access_level, created_at)
             VALUES (?, ?, ?, '2026-01-01T00:00:00Z')",
        )
        .bind(name)
        .bind(secret)
        .bind(level.as_str())
        .execute(&state.pool)
        .await
        .unwrap();
        token
    }

    async fn status_of(app: &Router, method: &str, uri: &str, bearer: &str) -> StatusCode {
        app.clone()
            .oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header("Authorization", format!("Bearer {bearer}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// One request with an optional device-session header; returns the status and the body text.
    async fn send_with_session(
        app: &Router,
        method: &str,
        uri: &str,
        bearer: &str,
        session: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {bearer}"));
        if let Some(session) = session {
            request = request.header(DEVICE_SESSION_HEADER, session);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Pairs a device of `level` through the real domain module, at `now`.
    async fn pair_device(
        state: &AppState,
        level: ApiTokenLevel,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::remote::Paired {
        let created = crate::remote::create_pairing_code(&state.pool, level, "test phone", now)
            .await
            .unwrap();
        match crate::remote::exchange(&state.pool, &created.code, now).await {
            Ok(paired) => paired,
            Err(_) => panic!("the pairing exchange of a fresh code must succeed"),
        }
    }

    const ALL_LEVELS: [ApiTokenLevel; 3] = [
        ApiTokenLevel::ReadOnly,
        ApiTokenLevel::RunCreating,
        ApiTokenLevel::Admin,
    ];

    /// The tests below this line grade an ordinary (non-owner) device unless they say otherwise;
    /// this shadows the glob-imported function with the owner flag fixed to false.
    fn remote_device_permits(level: ApiTokenLevel, method: &Method, route: &str) -> bool {
        super::remote_device_permits(level, false, false, method, route)
    }

    fn owner_permits(method: &Method, route: &str) -> bool {
        super::remote_device_permits(ApiTokenLevel::Admin, true, false, method, route)
    }

    /// Route templates under each owner segment.
    const OWNER_ROUTES: &[(&str, &str)] = &[
        ("POST", "/daemon/shutdown"),
        ("POST", "/daemon/update"),
        ("POST", "/system/shutdown"),
        ("POST", "/system/restart"),
        ("GET", "/system/update-readiness"),
        ("GET", "/system/autostart"),
        ("GET", "/api-tokens"),
        ("DELETE", "/api-tokens/{name}"),
        ("GET", "/config/secrets"),
        ("DELETE", "/config/secrets/{key}"),
        ("POST", "/backup"),
        ("GET", "/backups"),
        ("POST", "/backups/{name}/restore"),
        ("POST", "/sidecars/{name}/restart"),
        ("GET", "/fs/dirs"),
        ("POST", "/channels/{channel}/pairing"),
        ("GET", "/browser/sessions/{id}/live"),
        ("GET", "/journal/briefing"),
        ("POST", "/journal/seen"),
        ("POST", "/remote/pairing-codes"),
        ("GET", "/remote/devices"),
        ("DELETE", "/remote/devices/{id}"),
    ];

    #[test]
    fn owner_device_reaches_every_owner_segment() {
        for segment in REMOTE_OWNER_SEGMENTS {
            assert!(
                REMOTE_DENIED_SEGMENTS.contains(segment),
                "{segment} is an owner segment and must stay denied to the other levels"
            );
            assert!(
                OWNER_ROUTES
                    .iter()
                    .any(|(_, route)| route.trim_start_matches('/').starts_with(segment)),
                "no route below covers the owner segment {segment}"
            );
        }
        for (method, route) in OWNER_ROUTES {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            assert!(owner_permits(&method, route), "owner {method} {route}");
        }
        // The owner still reaches the admin and allow-listed working surfaces.
        for (method, route) in REMOTE_ADMIN_WORKING_ROUTES {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            assert!(owner_permits(&method, route), "owner {method} {route}");
        }
        assert!(owner_permits(&Method::GET, "/status"));
    }

    #[test]
    fn no_device_reaches_a_gateway_only_route() {
        for (method, route) in REMOTE_GATEWAY_ROUTES {
            assert!(!owner_permits(method, route), "owner {method} {route}");
            for level in ALL_LEVELS {
                assert!(
                    !remote_device_permits(level, method, route),
                    "{level:?} {method} {route}"
                );
            }
        }
        // Next to them the owner still manages devices and codes.
        assert!(owner_permits(&Method::GET, "/remote/devices"));
        assert!(owner_permits(&Method::POST, "/remote/pairing-codes"));
    }

    #[test]
    fn admin_device_is_still_refused_the_owner_segments() {
        for (method, route) in OWNER_ROUTES {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            for level in ALL_LEVELS {
                assert!(
                    !remote_device_permits(level, &method, route),
                    "{level:?} {method} {route}"
                );
            }
            // The flag is meaningless below Admin: it never lifts a lower level.
            for level in [ApiTokenLevel::ReadOnly, ApiTokenLevel::RunCreating] {
                assert!(
                    !super::remote_device_permits(level, true, false, &method, route),
                    "{level:?} with the owner flag {method} {route}"
                );
            }
        }
    }

    #[test]
    fn fs_dirs_is_refused_to_an_admin_device() {
        let route = "/fs/dirs";

        assert!(owner_permits(&Method::GET, route));
        for level in ALL_LEVELS {
            assert!(
                !remote_device_permits(level, &Method::GET, route),
                "{level:?} must not browse the tower"
            );
        }
        for scope in [Scope::Run(7), Scope::Service(Service::Remote)] {
            assert!(
                !permits(&scope, &Method::GET, route),
                "{scope:?} must not browse the tower"
            );
        }
    }

    #[test]
    fn owner_device_is_refused_agent_only_segments() {
        for segment in REMOTE_DENIED_SEGMENTS {
            if REMOTE_OWNER_SEGMENTS.contains(segment) {
                continue;
            }
            for route in [format!("/{segment}"), format!("/{segment}/{{id}}")] {
                for method in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
                    assert!(!owner_permits(&method, &route), "owner {method} {route}");
                }
            }
        }
        for route in ["/hooks", "/tasks/{id}/claim", "/brand-new-family/x", "/"] {
            assert!(!owner_permits(&Method::GET, route), "owner GET {route}");
            assert!(!owner_permits(&Method::POST, route), "owner POST {route}");
        }
    }

    #[test]
    fn owner_device_is_not_refused_the_device_refused_routes() {
        for (method, route) in REMOTE_DEVICE_REFUSED_ROUTES {
            assert!(owner_permits(method, route), "owner {method} {route}");
            assert!(
                !remote_device_permits(ApiTokenLevel::Admin, method, route),
                "admin {method} {route}"
            );
        }
    }

    /// Through the real middleware: a stored owner device reaches an owner route, an admin device
    /// paired the ordinary way does not.
    #[tokio::test]
    async fn the_gate_admits_an_owner_session_and_not_an_admin_one() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let admin = pair_device(&state, ApiTokenLevel::Admin, now).await;
        let created = crate::remote::create_pairing_code_for(
            &state.pool,
            ApiTokenLevel::Admin,
            true,
            "laptop",
            now,
        )
        .await
        .unwrap();
        let owner = crate::remote::exchange(&state.pool, &created.code, now)
            .await
            .ok()
            .unwrap();
        // `/daemon/shutdown` is a grave route: the owner needs a live step-up to get through it.
        assert!(
            crate::remote::grant_step_up(&state.pool, owner.device_id, now)
                .await
                .unwrap()
        );
        let app = protected_router(state);

        let (status, _) =
            send_with_session(&app, "POST", "/daemon/shutdown", &key, Some(&admin.session)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) =
            send_with_session(&app, "POST", "/daemon/shutdown", &key, Some(&owner.session)).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// An owner device paired the ordinary way (a code minted with the owner flag).
    async fn pair_owner(
        state: &AppState,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::remote::Paired {
        let created = crate::remote::create_pairing_code_for(
            &state.pool,
            ApiTokenLevel::Admin,
            true,
            "laptop",
            now,
        )
        .await
        .unwrap();
        crate::remote::exchange(&state.pool, &created.code, now)
            .await
            .ok()
            .unwrap()
    }

    /// Every entry of `GRAVE_ROUTES` mounted behind the gate, plus one owner route that is not
    /// grave. `{param}` segments are filled with a literal when a request is built.
    fn grave_router(state: AppState) -> Router {
        let mut router = Router::new().route("/sidecars/{name}/restart", post(|| async {}));
        for (method, route) in GRAVE_ROUTES {
            let filter = axum::routing::MethodFilter::try_from(method.clone()).unwrap();
            router = router.route(route, axum::routing::on(filter, || async {}));
        }
        router
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_token,
            ))
            .with_state(state)
    }

    fn concrete(route: &str) -> String {
        route
            .split('/')
            .map(|part| if is_param(part) { "1" } else { part })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// A paired device that has not confirmed afresh cannot take a chat's package, nor push one in.
    #[tokio::test]
    async fn a_device_without_step_up_cannot_take_a_package() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let owner = pair_owner(&state, chrono::Utc::now()).await;
        let app = grave_router(state);

        for (method, route) in [
            ("POST", "/assistant/chats/{chat_id}/transfer/begin"),
            ("GET", "/assistant/chats/{chat_id}/transfer/package"),
            ("POST", "/assistant/chats/{chat_id}/transfer/finish"),
            ("POST", "/assistant/chats/import"),
        ] {
            assert!(
                GRAVE_ROUTES
                    .iter()
                    .any(|(m, r)| m.as_str() == method && *r == route),
                "{method} {route} must be a grave route"
            );
            let (status, body) =
                send_with_session(&app, method, &concrete(route), &key, Some(&owner.session)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {route}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({ "refusal": "step_up_required" }),
                "{method} {route}"
            );
        }
    }

    #[tokio::test]
    async fn a_grave_route_without_step_up_is_refused() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let owner = pair_owner(&state, chrono::Utc::now()).await;
        let app = grave_router(state);

        for (method, route) in GRAVE_ROUTES {
            let (status, body) = send_with_session(
                &app,
                method.as_str(),
                &concrete(route),
                &key,
                Some(&owner.session),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {route}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({ "refusal": "step_up_required" }),
                "{method} {route}"
            );
        }
        // A route that is not grave is not asked for the step-up.
        let (status, _) = send_with_session(
            &app,
            "POST",
            "/sidecars/echo/restart",
            &key,
            Some(&owner.session),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn step_up_opens_every_grave_route_for_five_minutes() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let owner = pair_owner(&state, chrono::Utc::now()).await;
        assert!(
            crate::remote::grant_step_up(&state.pool, owner.device_id, chrono::Utc::now())
                .await
                .unwrap()
        );
        let (until,): (String,) =
            sqlx::query_as("SELECT stepup_until FROM remote_devices WHERE id = ?")
                .bind(owner.device_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let until = chrono::DateTime::parse_from_rfc3339(&until).unwrap();
        let ahead = until.with_timezone(&chrono::Utc) - chrono::Utc::now();
        assert!(
            ahead > chrono::Duration::minutes(4) && ahead <= crate::remote::STEP_UP_WINDOW,
            "the window is five minutes, got {ahead}"
        );
        let app = grave_router(state);

        for (method, route) in GRAVE_ROUTES {
            let (status, body) = send_with_session(
                &app,
                method.as_str(),
                &concrete(route),
                &key,
                Some(&owner.session),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{method} {route}: {body}");
        }
    }

    /// Past, malformed and implausibly distant `stepup_until` values all read as "not stepped up".
    #[tokio::test]
    async fn step_up_expires() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let owner = pair_owner(&state, chrono::Utc::now()).await;
        let app = grave_router(state.clone());
        let now = chrono::Utc::now();

        let stamps = [
            (now - chrono::Duration::seconds(1)).to_rfc3339(),
            (now - chrono::Duration::days(1)).to_rfc3339(),
            (now + chrono::Duration::days(365)).to_rfc3339(),
            "not a date".to_owned(),
            String::new(),
        ];
        for stamp in stamps {
            sqlx::query("UPDATE remote_devices SET stepup_until = ? WHERE id = ?")
                .bind(&stamp)
                .bind(owner.device_id)
                .execute(&state.pool)
                .await
                .unwrap();
            let (status, body) =
                send_with_session(&app, "POST", "/daemon/shutdown", &key, Some(&owner.session))
                    .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{stamp:?}");
            assert!(body.contains("step_up_required"), "{stamp:?}");
        }
    }

    #[tokio::test]
    async fn a_new_session_does_not_inherit_step_up() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let first = pair_owner(&state, now).await;
        crate::remote::grant_step_up(&state.pool, first.device_id, now)
            .await
            .unwrap();
        // Logging in again is a new pairing: a new row, a new session, nothing carried over.
        let second = pair_owner(&state, now).await;
        assert_ne!(first.device_id, second.device_id);
        let app = grave_router(state);

        let (status, _) =
            send_with_session(&app, "POST", "/daemon/shutdown", &key, Some(&first.session)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = send_with_session(
            &app,
            "POST",
            "/daemon/shutdown",
            &key,
            Some(&second.session),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("step_up_required"));
    }

    #[tokio::test]
    async fn the_desktop_shell_is_never_asked_for_step_up() {
        let state = test_state("control-token").await;
        let app = grave_router(state);

        for (method, route) in GRAVE_ROUTES {
            let (status, body) = send_with_session(
                &app,
                method.as_str(),
                &concrete(route),
                "control-token",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{method} {route}: {body}");
        }
    }

    /// Every entry names a route the daemon really registers, with that method, so the table cannot
    /// protect a path nobody serves while the real one is open. Read from the production source.
    #[test]
    fn every_grave_route_is_a_registered_route() {
        fn walk(dir: &std::path::Path, found: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.extension().is_none_or(|e| e != "rs") || name.contains("conformance") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let cut = source
                    .match_indices("#[cfg(test)]")
                    .find(|(at, attr)| source[at + attr.len()..].trim_start().starts_with("mod "))
                    .map_or(source.len(), |(at, _)| at);
                for part in source[..cut].split(".route(").skip(1) {
                    let Some(literal) = part.trim_start().strip_prefix('"') else {
                        continue;
                    };
                    let Some((route, rest)) = literal.split_once('"') else {
                        continue;
                    };
                    // The handlers of this route: up to the next `.route(` (cut by the split) and
                    // no further than the end of the function that builds the router.
                    let handlers = rest.split("\n}").next().unwrap_or(rest);
                    found.push((route.to_owned(), handlers.to_owned()));
                }
            }
        }

        let mut found = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.len() > 50, "the route scan found too little");
        for (method, route) in GRAVE_ROUTES {
            let call = format!("{}(", method.as_str().to_ascii_lowercase());
            assert!(
                found
                    .iter()
                    .any(|(path, handlers)| path == route && handlers.contains(&call)),
                "{method} {route} is in GRAVE_ROUTES but no `.route(\"{route}\", ..{call}..)` registers it"
            );
        }
    }

    #[tokio::test]
    async fn remote_key_alone_reaches_only_the_pairing_exchange() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "POST", "/remote/pair", &key).await,
            StatusCode::OK
        );
        for (method, uri) in [
            ("GET", "/status"),
            ("GET", "/runs"),
            ("POST", "/runs"),
            ("GET", "/secret"),
            ("GET", "/remote/session"),
            ("POST", "/remote/logout"),
            ("GET", "/remote/devices"),
            ("POST", "/remote/pairing-codes"),
        ] {
            assert_eq!(
                status_of(&app, method, uri, &key).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn remote_session_resolves_to_the_device_level() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let read_only = pair_device(&state, ApiTokenLevel::ReadOnly, now).await;
        let run_creating = pair_device(&state, ApiTokenLevel::RunCreating, now).await;
        let admin = pair_device(&state, ApiTokenLevel::Admin, now).await;
        let app = protected_router(state);

        let code = |method: &'static str, uri: &'static str, session: &str| {
            let app = app.clone();
            let key = key.clone();
            let session = session.to_owned();
            async move {
                send_with_session(&app, method, uri, &key, Some(&session))
                    .await
                    .0
            }
        };

        assert_eq!(
            code("GET", "/status", &read_only.session).await,
            StatusCode::OK
        );
        assert_eq!(
            code("POST", "/runs", &read_only.session).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            code("GET", "/secret", &read_only.session).await,
            StatusCode::FORBIDDEN
        );

        assert_eq!(
            code("GET", "/status", &run_creating.session).await,
            StatusCode::OK
        );
        assert_eq!(
            code("POST", "/runs", &run_creating.session).await,
            StatusCode::OK
        );
        assert_eq!(
            code("GET", "/secret", &run_creating.session).await,
            StatusCode::FORBIDDEN
        );

        assert_eq!(code("POST", "/runs", &admin.session).await, StatusCode::OK);
        // An admin-only route inside an allowed segment: Admin reaches it, the lower levels do not.
        assert_eq!(
            code("POST", "/proposals/1/approve", &admin.session).await,
            StatusCode::OK
        );
        for session in [&read_only.session, &run_creating.session] {
            assert_eq!(
                code("POST", "/proposals/1/approve", session).await,
                StatusCode::FORBIDDEN
            );
        }
        // Outside the allow-list even Admin is refused: `/secret` is in no allowed segment.
        assert_eq!(
            code("GET", "/secret", &admin.session).await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn remote_revocation_applies_on_the_next_request() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let device = pair_device(&state, ApiTokenLevel::Admin, now).await;
        let pool = state.pool.clone();
        let app = protected_router(state);

        let (before, _) =
            send_with_session(&app, "GET", "/status", &key, Some(&device.session)).await;
        assert_eq!(before, StatusCode::OK);

        assert!(
            crate::remote::revoke_device(&pool, device.device_id, now)
                .await
                .unwrap()
        );

        let (after, body) =
            send_with_session(&app, "GET", "/status", &key, Some(&device.session)).await;
        assert_eq!(after, StatusCode::UNAUTHORIZED);
        assert!(body.contains("session_invalid"));
    }

    #[tokio::test]
    async fn remote_expired_or_unknown_session_is_401_session_invalid() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        // Paired 31 days ago: past the 30-day absolute lifetime by the time the request is made.
        let long_ago = chrono::Utc::now() - chrono::Duration::days(31);
        let expired = pair_device(&state, ApiTokenLevel::Admin, long_ago).await;
        let app = protected_router(state);

        for session in [expired.session.as_str(), "nos_device_unknown", "", "x y"] {
            let (status, body) =
                send_with_session(&app, "GET", "/status", &key, Some(session)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "session {session:?}");
            assert_eq!(body, r#"{"refusal":"session_invalid"}"#);
        }
        // The refusal comes before any route logic, so even the pairing route is shut.
        let (status, _) = send_with_session(
            &app,
            "POST",
            "/remote/pair",
            &key,
            Some("nos_device_unknown"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// Owner and control-only routes: one per denied first segment, plus the whole remote owner
    /// surface and the token surface.
    const REMOTE_OWNER_ONLY: &[(&str, &str)] = &[
        ("POST", "/daemon/shutdown"),
        ("POST", "/system/shutdown"),
        ("POST", "/system/storage/compact"),
        ("GET", "/system/autostart"),
        ("PUT", "/system/autostart"),
        ("GET", "/api-tokens"),
        ("POST", "/api-tokens"),
        ("DELETE", "/api-tokens/some-token"),
        ("GET", "/config/secrets"),
        ("DELETE", "/config/secrets/some-key"),
        ("POST", "/backup"),
        ("GET", "/backups"),
        ("POST", "/backups/some-backup/restore"),
        ("POST", "/sidecars/web/restart"),
        ("POST", "/channels/telegram/pairing"),
        ("GET", "/browser/sessions/1/live"),
        ("POST", "/browser/open"),
        ("POST", "/remote/pair"),
        ("POST", "/remote/pairing-codes"),
        ("GET", "/remote/devices"),
        ("DELETE", "/remote/devices/1"),
    ];

    #[tokio::test]
    async fn remote_owner_and_control_only_routes_are_refused_to_every_level() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let mut sessions = Vec::new();
        for level in ALL_LEVELS {
            sessions.push((level, pair_device(&state, level, now).await.session));
        }
        let app = protected_router(state);

        for (level, session) in &sessions {
            for (method, uri) in REMOTE_OWNER_ONLY {
                let (status, _) = send_with_session(&app, method, uri, &key, Some(session)).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{level:?} device must not reach {method} {uri}"
                );
            }
        }

        // The same on the pure function, with route templates, so a route the test router does not
        // mount is still covered. And the list itself is pinned: shrinking it is a decision.
        for level in ALL_LEVELS {
            for (method, route) in [
                ("POST", "/daemon/shutdown"),
                ("POST", "/system/shutdown"),
                ("GET", "/config/secrets"),
                ("DELETE", "/config/secrets/{key}"),
                ("DELETE", "/api-tokens/{name}"),
                ("POST", "/backups/{name}/restore"),
                ("POST", "/sidecars/{name}/restart"),
                ("POST", "/channels/{channel}/pairing"),
                ("GET", "/browser/sessions/{id}/live"),
                ("POST", "/remote/pair"),
                ("DELETE", "/remote/devices/{id}"),
            ] {
                assert!(
                    !remote_device_permits(
                        level,
                        &Method::from_bytes(method.as_bytes()).unwrap(),
                        route
                    ),
                    "{level:?} {method} {route}"
                );
            }
        }
        assert_eq!(
            REMOTE_ALLOWED_SEGMENTS,
            [
                "status",
                "health",
                "concurrency",
                "capacity",
                "autopilot",
                "projects",
                "runs",
                "jobs",
                "presets",
                "fleet",
                "feed",
                "analytics",
                "route",
                "proposals",
                "scoreboard",
                "shadow-decisions",
                // `/stepup/*` only lets an authenticated device make a step-up ticket for itself; the route that consumes a ticket is under `/remote/step-up/` and stays gateway-only.
                "stepup",
                "vcs",
            ]
        );
    }

    /// The owner-device exception under `central` is exactly two routes, and `central` stays a
    /// denied segment: the exception is the only way in.
    #[test]
    fn remote_owner_routes_are_exactly_the_two_and_sit_in_agent_only_central() {
        assert_eq!(
            REMOTE_OWNER_ROUTES,
            [
                (Method::POST, "/central/projects/{uid}/take"),
                (Method::GET, "/central/clone-default"),
            ]
        );
        for (_, route) in REMOTE_OWNER_ROUTES {
            assert_eq!(
                route.trim_start_matches('/').split('/').next(),
                Some("central")
            );
        }
        assert!(
            REMOTE_AGENT_ONLY_SEGMENTS
                .iter()
                .any(|(segment, _)| *segment == "central")
        );
        assert!(REMOTE_DENIED_SEGMENTS.contains(&"central"));
    }

    /// `vcs` is open to devices but graded by level: a read-only phone lists and reads queue
    /// requests, never waits on one, submits one or approves one.
    #[test]
    fn remote_device_reaches_the_vcs_queue_graded_by_level() {
        assert!(remote_device_permits(
            ApiTokenLevel::ReadOnly,
            &Method::GET,
            "/vcs/requests"
        ));
        assert!(remote_device_permits(
            ApiTokenLevel::ReadOnly,
            &Method::GET,
            "/vcs/requests/{id}"
        ));
        for (method, route) in [
            (Method::GET, "/vcs/requests/{id}/wait"),
            (Method::POST, "/vcs/requests"),
            (Method::POST, "/vcs/requests/{id}/approve"),
            (Method::POST, "/vcs/requests/{id}/refuse"),
        ] {
            assert!(
                !remote_device_permits(ApiTokenLevel::ReadOnly, &method, route),
                "ReadOnly {method} {route}"
            );
        }
        assert!(remote_device_permits(
            ApiTokenLevel::Admin,
            &Method::POST,
            "/vcs/requests/{id}/approve"
        ));
    }

    /// An Admin device is graded by explicit lists, not a deny-list: `hooks` and any route family
    /// nobody listed are refused to every level.
    #[test]
    fn remote_admin_device_is_refused_hooks_and_unlisted_families() {
        for level in ALL_LEVELS {
            for (method, route) in [
                (Method::GET, "/hooks"),
                (Method::POST, "/hooks/{id}"),
                (Method::GET, "/brand-new-family/x"),
                (Method::GET, "/"),
            ] {
                assert!(
                    !remote_device_permits(level, &method, route),
                    "{level:?} {method} {route}"
                );
            }
        }
    }

    /// Real route templates of working surfaces an Admin device reaches: chat API, files, knowledge.
    const REMOTE_ADMIN_WORKING_ROUTES: &[(&str, &str)] = &[
        ("GET", "/assistant/chats"),
        ("POST", "/assistant/chats"),
        ("GET", "/assistant/chats/archived-count"),
        ("GET", "/assistant/chats/{chat_id}"),
        ("POST", "/assistant/chats/{chat_id}/relay"),
        // Lists across paired machines: the shell reads and edits a remote machine's chat lists,
        // groups and search, and forwards a message to a chat there.
        ("GET", "/assistant/search"),
        ("POST", "/assistant/message"),
        ("POST", "/assistant/chats/{chat_id}/forward"),
        ("GET", "/assistant/chat-groups"),
        ("POST", "/assistant/chat-groups"),
        ("PATCH", "/assistant/chat-groups/{group_id}"),
        ("DELETE", "/assistant/chat-groups/{group_id}"),
        ("PUT", "/assistant/chats/{chat_id}/group"),
        ("POST", "/assistant/chats/{chat_id}/restore"),
        ("GET", "/notifications/pending"),
        ("GET", "/files"),
        ("GET", "/files/download"),
        ("POST", "/files/folder"),
        ("POST", "/files/upload"),
        ("GET", "/knowledge"),
        ("POST", "/knowledge/recall"),
        ("POST", "/knowledge/{id}/revert"),
        ("GET", "/team-runs"),
    ];

    #[test]
    fn remote_admin_device_reaches_working_surfaces_but_not_the_hard_deny_set() {
        for (method, route) in REMOTE_ADMIN_WORKING_ROUTES {
            assert!(
                remote_device_permits(
                    ApiTokenLevel::Admin,
                    &Method::from_bytes(method.as_bytes()).unwrap(),
                    route
                ),
                "Admin {method} {route}"
            );
        }
        for (method, route) in [
            ("POST", "/daemon/shutdown"),
            ("POST", "/daemon/update"),
            ("POST", "/system/shutdown"),
            ("POST", "/system/restart"),
            ("POST", "/system/storage/compact"),
            ("GET", "/system/autostart"),
            ("PUT", "/system/autostart"),
            ("GET", "/config/secrets"),
            ("DELETE", "/config/secrets/{key}"),
            ("GET", "/api-tokens"),
            ("POST", "/api-tokens"),
            ("DELETE", "/api-tokens/{name}"),
            ("GET", "/remote/devices"),
            ("DELETE", "/remote/devices/{id}"),
            ("POST", "/remote/pairing-codes"),
            ("POST", "/remote/pair"),
            ("POST", "/sidecars/{name}/restart"),
            ("POST", "/channels/{channel}/pairing"),
            ("GET", "/browser/sessions/{id}/live"),
            ("POST", "/browser/open"),
            ("POST", "/backup"),
            ("GET", "/backups"),
            ("POST", "/backups/{name}/restore"),
            ("POST", "/assistant/browser-agents"),
            ("POST", "/email/incoming"),
            ("GET", "/email/cursor"),
        ] {
            assert!(
                !remote_device_permits(
                    ApiTokenLevel::Admin,
                    &Method::from_bytes(method.as_bytes()).unwrap(),
                    route
                ),
                "Admin {method} {route}"
            );
        }
    }

    /// Each refusal inside an admin segment names a route the daemon really registers, so a renamed
    /// handler cannot leave a refusal pointing at nothing while the new path falls to the admin grant.
    #[test]
    fn remote_refused_routes_are_registered_and_refused_at_every_level() {
        fn collect(dir: &std::path::Path, routes: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, routes);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let cut = source
                    .match_indices("#[cfg(test)]")
                    .find(|(at, attr)| source[at + attr.len()..].trim_start().starts_with("mod "))
                    .map_or(source.len(), |(at, _)| at);
                for part in source[..cut].split(".route(").skip(1) {
                    if let Some(literal) = part.trim_start().strip_prefix('"') {
                        routes.push(literal.chars().take_while(|c| *c != '"').collect());
                    }
                }
            }
        }

        let mut registered = Vec::new();
        collect(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/http"),
            &mut registered,
        );
        for (method, route) in REMOTE_DEVICE_REFUSED_ROUTES {
            assert!(
                registered.iter().any(|r| r == route),
                "{method} {route} is refused to devices but no handler registers it"
            );
            for level in [
                ApiTokenLevel::ReadOnly,
                ApiTokenLevel::RunCreating,
                ApiTokenLevel::Admin,
            ] {
                assert!(
                    !remote_device_permits(level, method, route),
                    "{level:?} {method} {route}"
                );
            }
        }
    }

    #[test]
    fn remote_non_admin_devices_do_not_reach_admin_segments() {
        for level in [ApiTokenLevel::ReadOnly, ApiTokenLevel::RunCreating] {
            for (method, route) in REMOTE_ADMIN_WORKING_ROUTES {
                assert!(
                    !remote_device_permits(
                        level,
                        &Method::from_bytes(method.as_bytes()).unwrap(),
                        route
                    ),
                    "{level:?} {method} {route}"
                );
            }
            for (method, route) in [
                (Method::GET, "/loadout/tools"),
                (Method::POST, "/loadout/tools/{id}/approve"),
            ] {
                assert!(
                    !remote_device_permits(level, &method, route),
                    "{level:?} {method} {route}"
                );
            }
        }
    }

    /// The per-conversation compaction switch sits under `assistant`: only an Admin device reaches
    /// it, and no scoped API token has it in a table. Pinned because a future table entry would
    /// quietly open a chat write to keys minted for reading.
    #[test]
    fn the_auto_compact_switch_is_an_admin_only_chat_write() {
        let route = "/assistant/chats/{chat_id}/auto-compact";
        for level in [ApiTokenLevel::ReadOnly, ApiTokenLevel::RunCreating] {
            assert!(
                !grants(&Scope::ApiToken(level), &Method::PUT, route, Target::Route),
                "{level:?} token"
            );
            assert!(
                !remote_device_permits(level, &Method::PUT, route),
                "{level:?} device"
            );
        }
        assert!(grants(
            &Scope::ApiToken(ApiTokenLevel::Admin),
            &Method::PUT,
            route,
            Target::Route
        ));
        assert!(remote_device_permits(
            ApiTokenLevel::Admin,
            &Method::PUT,
            route
        ));
    }

    /// An Admin device may read and edit `/settings`; lower roles may not, reads included (a
    /// settings document holds shortcuts, accounts and gate commands).
    #[test]
    fn remote_admin_device_reaches_settings_and_lower_roles_do_not() {
        let routes = [
            (Method::GET, "/settings"),
            (Method::GET, "/settings/{scope}/{name}"),
            (Method::PUT, "/settings/{scope}/{name}"),
            (Method::GET, "/settings/{scope}/{name}/history"),
            (Method::POST, "/settings/{scope}/{name}/rollback/{version}"),
        ];
        for (method, route) in &routes {
            assert!(
                remote_device_permits(ApiTokenLevel::Admin, method, route),
                "Admin {method} {route}"
            );
            for level in [ApiTokenLevel::ReadOnly, ApiTokenLevel::RunCreating] {
                assert!(
                    !remote_device_permits(level, method, route),
                    "{level:?} {method} {route}"
                );
            }
        }
    }

    #[test]
    fn remote_device_reaches_an_allow_listed_route_at_the_right_level() {
        assert!(remote_device_permits(
            ApiTokenLevel::ReadOnly,
            &Method::GET,
            "/status"
        ));
        assert!(remote_device_permits(
            ApiTokenLevel::ReadOnly,
            &Method::GET,
            "/runs/{id}"
        ));
        assert!(!remote_device_permits(
            ApiTokenLevel::ReadOnly,
            &Method::POST,
            "/runs"
        ));
        assert!(remote_device_permits(
            ApiTokenLevel::RunCreating,
            &Method::POST,
            "/runs"
        ));
        assert!(remote_device_permits(
            ApiTokenLevel::Admin,
            &Method::POST,
            "/proposals/{id}/approve"
        ));
        assert!(!remote_device_permits(
            ApiTokenLevel::RunCreating,
            &Method::POST,
            "/proposals/{id}/approve"
        ));
    }

    /// `GET /email/queue` is granted to read-only API tokens, but `email` is outside the device
    /// allow-list, so a read-only device is refused it.
    #[test]
    fn read_only_device_is_refused_a_read_only_token_route_outside_the_allow_list() {
        assert!(route_is_listed(
            READ_ONLY_ROUTES,
            &Method::GET,
            "/email/queue"
        ));
        assert!(!remote_device_permits(
            ApiTokenLevel::ReadOnly,
            &Method::GET,
            "/email/queue"
        ));
    }

    #[test]
    fn a_device_session_cannot_read_or_change_the_machine_role() {
        for method in [Method::GET, Method::PUT] {
            for level in ALL_LEVELS {
                assert!(
                    !remote_device_permits(level, &method, "/machine"),
                    "{level:?} {method}"
                );
                assert!(
                    !super::remote_device_permits(level, true, false, &method, "/machine"),
                    "owner {level:?} {method}"
                );
            }
        }
    }

    /// Local callers are unchanged: the control token (no device session) and an Admin API token
    /// still reach the routes a device is refused.
    #[tokio::test]
    async fn local_callers_still_reach_routes_denied_to_devices() {
        let state = test_state("expected-token").await;
        let admin = stored_api_token(&state, "boss", ApiTokenLevel::Admin).await;
        let app = protected_router(state);

        for (method, uri) in [("GET", "/secret"), ("POST", "/daemon/shutdown")] {
            for bearer in ["expected-token", admin.as_str()] {
                assert_eq!(
                    status_of(&app, method, uri, bearer).await,
                    StatusCode::OK,
                    "{method} {uri}"
                );
            }
        }
        for level in ALL_LEVELS {
            assert!(!remote_device_permits(level, &Method::GET, "/secret"));
        }
    }

    /// Every first segment the daemon registers is classified for devices: in
    /// [`REMOTE_ALLOWED_SEGMENTS`] or [`REMOTE_DENIED_SEGMENTS`]. Axum cannot enumerate a built
    /// router, so this scans `core/src` for `.route(` followed by a `"/..."` literal (production
    /// code only), so a new file is covered. A new route family fails here until listed.
    #[test]
    fn every_route_prefix_is_classified_for_remote_devices() {
        fn walk(dir: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.extension().is_none_or(|e| e != "rs") || name.contains("conformance") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                // Cut at the test module, not at a bare `#[cfg(test)]` attribute: a file may carry
                // `#[cfg(test)] use ...;` far above its routes.
                let cut = source
                    .match_indices("#[cfg(test)]")
                    .find(|(at, attr)| source[at + attr.len()..].trim_start().starts_with("mod "))
                    .map_or(source.len(), |(at, _)| at);
                let production = &source[..cut];
                for part in production.split(".route(").skip(1) {
                    let Some(literal) = part.trim_start().strip_prefix("\"/") else {
                        continue;
                    };
                    let segment: String = literal
                        .chars()
                        .take_while(|c| !matches!(c, '/' | '"' | '{'))
                        .collect();
                    if !segment.is_empty() {
                        found.insert(segment);
                    }
                }
            }
        }

        let mut found = std::collections::BTreeSet::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(
            found.len() > 20 && found.contains("projects") && found.contains("loadout"),
            "the route scan found too little: {found:?}"
        );
        let unclassified: Vec<&String> = found
            .iter()
            .filter(|segment| {
                !REMOTE_ALLOWED_SEGMENTS.contains(&segment.as_str())
                    && !REMOTE_ADMIN_SEGMENTS.contains(&segment.as_str())
                    && !REMOTE_OWNER_SEGMENTS.contains(&segment.as_str())
                    && !REMOTE_AGENT_ONLY_SEGMENTS
                        .iter()
                        .any(|(s, _)| *s == segment.as_str())
            })
            .collect();
        assert!(
            unclassified.is_empty(),
            "route prefixes in none of REMOTE_ALLOWED_SEGMENTS, REMOTE_ADMIN_SEGMENTS, REMOTE_OWNER_SEGMENTS, REMOTE_AGENT_ONLY_SEGMENTS: {unclassified:?}"
        );
        for segment in found.iter() {
            let hits = [
                REMOTE_ALLOWED_SEGMENTS.contains(&segment.as_str()),
                REMOTE_ADMIN_SEGMENTS.contains(&segment.as_str()),
                REMOTE_OWNER_SEGMENTS.contains(&segment.as_str()),
                REMOTE_AGENT_ONLY_SEGMENTS
                    .iter()
                    .any(|(s, _)| *s == segment.as_str()),
            ]
            .iter()
            .filter(|hit| **hit)
            .count();
            assert_eq!(hits, 1, "{segment} must be in exactly one list");
        }
        for (segment, reason) in REMOTE_AGENT_ONLY_SEGMENTS {
            assert!(
                !reason.trim().is_empty(),
                "{segment} is agent-only without a reason"
            );
        }
        // REMOTE_DENIED_SEGMENTS (the non-owner refusal list) is exactly OWNER + AGENT_ONLY.
        let mut denied: Vec<&str> = REMOTE_DENIED_SEGMENTS.to_vec();
        let mut expected: Vec<&str> = REMOTE_OWNER_SEGMENTS
            .iter()
            .copied()
            .chain(REMOTE_AGENT_ONLY_SEGMENTS.iter().map(|(s, _)| *s))
            .collect();
        denied.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            denied, expected,
            "REMOTE_DENIED_SEGMENTS must equal REMOTE_OWNER_SEGMENTS plus REMOTE_AGENT_ONLY_SEGMENTS"
        );
    }

    /// The device-facing step-up segment is deliberately tiny. The gateway-only ticket routes
    /// live under `/remote/step-up/`, so adding another `/stepup/*` route needs an explicit review.
    #[test]
    fn stepup_routes_are_exactly_the_ticket_and_status_routes() {
        fn walk(dir: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.extension().is_none_or(|extension| extension != "rs")
                    || name.contains("conformance")
                {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let cut = source
                    .match_indices("#[cfg(test)]")
                    .find(|(at, attr)| source[at + attr.len()..].trim_start().starts_with("mod "))
                    .map_or(source.len(), |(at, _)| at);
                for part in source[..cut].split(".route(").skip(1) {
                    let Some(literal) = part.trim_start().strip_prefix('"') else {
                        continue;
                    };
                    let Some((route, _)) = literal.split_once('"') else {
                        continue;
                    };
                    if route.starts_with("/stepup/") {
                        found.insert(route.to_owned());
                    }
                }
            }
        }

        let mut found = std::collections::BTreeSet::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert_eq!(
            found.iter().map(String::as_str).collect::<Vec<_>>(),
            ["/stepup/status", "/stepup/ticket"]
        );
    }

    #[tokio::test]
    async fn a_device_session_is_refused_from_consuming_a_step_up_ticket() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let device = pair_owner(&state, chrono::Utc::now()).await;
        let app = protected_router(state);

        let (status, _) = send_with_session(
            &app,
            "POST",
            "/remote/step-up/ticket/consume",
            &key,
            Some(&device.session),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// The three lists are pairwise disjoint, and the hard-deny set never leaks into the allowed or admin lists.
    #[test]
    fn remote_segment_lists_are_disjoint_and_the_hard_deny_set_stays_denied() {
        for segment in REMOTE_ALLOWED_SEGMENTS {
            assert!(
                !REMOTE_DENIED_SEGMENTS.contains(segment),
                "{segment} is in allowed and denied"
            );
            assert!(
                !REMOTE_ADMIN_SEGMENTS.contains(segment),
                "{segment} is in allowed and admin"
            );
        }
        for segment in REMOTE_ADMIN_SEGMENTS {
            assert!(
                !REMOTE_DENIED_SEGMENTS.contains(segment),
                "{segment} is in admin and denied"
            );
        }
        for segment in [
            "daemon",
            "system",
            "config",
            "backup",
            "backups",
            "api-tokens",
            "sidecars",
            "channels",
            "remote",
            "browser",
        ] {
            assert!(
                REMOTE_DENIED_SEGMENTS.contains(&segment),
                "{segment} must stay hard-denied"
            );
        }
    }

    /// `route_index/mod.rs` opens with `#[cfg(test)] mod tests;`, which makes the guard test above cut
    /// the file before `/routes/search`, so the segment is pinned here instead.
    #[test]
    fn the_routes_segment_is_explicitly_denied_to_remote_devices() {
        assert!(
            REMOTE_DENIED_SEGMENTS.contains(&"routes"),
            "`routes` must be hard-denied to remote devices"
        );
    }

    #[tokio::test]
    async fn remote_self_routes_are_open_to_every_level_and_nothing_else_under_remote() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let mut devices = Vec::new();
        for level in ALL_LEVELS {
            devices.push((level, pair_device(&state, level, now).await.session));
        }
        let app = protected_router(state);

        for (level, session) in &devices {
            for (method, uri) in [("GET", "/remote/session"), ("POST", "/remote/logout")] {
                let (status, _) = send_with_session(&app, method, uri, &key, Some(session)).await;
                assert_eq!(status, StatusCode::OK, "{level:?} {method} {uri}");
            }
        }

        for level in ALL_LEVELS {
            assert!(remote_device_permits(
                level,
                &Method::GET,
                "/remote/session"
            ));
            assert!(remote_device_permits(
                level,
                &Method::POST,
                "/remote/logout"
            ));
            // Right path, wrong method, and every sibling under /remote: all refused.
            assert!(!remote_device_permits(
                level,
                &Method::POST,
                "/remote/session"
            ));
            assert!(!remote_device_permits(
                level,
                &Method::GET,
                "/remote/logout"
            ));
            for (method, route) in [
                (Method::POST, "/remote/pair"),
                (Method::GET, "/remote/devices"),
                (Method::DELETE, "/remote/devices/{id}"),
                (Method::POST, "/remote/pairing-codes"),
                (Method::GET, "/remote/anything-new"),
            ] {
                assert!(
                    !remote_device_permits(level, &method, route),
                    "{level:?} {route}"
                );
            }
        }
    }

    #[tokio::test]
    async fn remote_session_header_does_not_change_the_control_token() {
        let state = test_state("expected-token").await;
        let now = chrono::Utc::now();
        let read_only = pair_device(&state, ApiTokenLevel::ReadOnly, now).await;
        let app = protected_router(state);

        // Neither a garbage header nor a valid read-only session downgrades the control token.
        for session in ["nos_device_unknown", read_only.session.as_str()] {
            for (method, uri) in [("GET", "/secret"), ("POST", "/daemon/shutdown")] {
                let (status, _) =
                    send_with_session(&app, method, uri, "expected-token", Some(session)).await;
                assert_eq!(status, StatusCode::OK, "{method} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn remote_key_dies_when_disarmed() {
        let state = test_state("expected-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let device = pair_device(&state, ApiTokenLevel::Admin, now).await;
        let pool = state.pool.clone();
        let app = protected_router(state);

        assert!(crate::remote::is_armed(&pool).await.unwrap());
        assert_eq!(
            status_of(&app, "POST", "/remote/pair", &key).await,
            StatusCode::OK
        );

        crate::remote::disarm(&pool).await.unwrap();

        assert!(!crate::remote::is_armed(&pool).await.unwrap());
        assert_eq!(
            status_of(&app, "POST", "/remote/pair", &key).await,
            StatusCode::UNAUTHORIZED
        );
        // A still-valid device session is worthless without the gateway's key.
        let (status, _) =
            send_with_session(&app, "GET", "/status", &key, Some(&device.session)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    async fn post_status_with_run_header(
        app: &Router,
        uri: &str,
        bearer: &str,
        run_id: Option<&str>,
    ) -> StatusCode {
        let mut request = HttpRequest::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", format!("Bearer {bearer}"));
        if let Some(run_id) = run_id {
            request = request.header(crate::daemon_client::RUN_ID_HEADER, run_id);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    async fn list_loadout(state: &AppState, run_id: i64, tools: &str) {
        sqlx::query(
            "INSERT INTO run_loadout (run_id, agent_id, team_id, tools, resolved_at)
             VALUES (?, NULL, NULL, ?, '2026-10-08T00:00:00Z')",
        )
        .bind(run_id)
        .bind(tools)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn node_run_of_team_run(state: &AppState, team_run_id: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at, team_run_id)
             VALUES ('x', 'running', 'worktree', '2026-01-01T00:00:00Z', ?)",
        )
        .bind(team_run_id)
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    #[tokio::test]
    async fn loadout_a_run_key_reaches_a_loadout_route_only_with_a_listing_row() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        let (id, token) = running_run_with_token(&state).await;

        for uri in ["/loadout/tool-requests", "/web/read"] {
            assert_eq!(
                post_status_with_run_header(&app, uri, &token, None).await,
                StatusCode::FORBIDDEN,
                "{uri} with no run_loadout row"
            );
        }

        list_loadout(&state, id, r#"["verify"]"#).await;
        for uri in ["/loadout/tool-requests", "/web/read"] {
            assert_eq!(
                post_status_with_run_header(&app, uri, &token, None).await,
                StatusCode::FORBIDDEN,
                "{uri} with a row that does not list its tool"
            );
        }

        sqlx::query("UPDATE run_loadout SET tools = ? WHERE run_id = ?")
            .bind(r#"["request_tool"]"#)
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            post_status_with_run_header(&app, "/loadout/tool-requests", &token, None).await,
            StatusCode::OK
        );
        assert_eq!(
            post_status_with_run_header(&app, "/web/read", &token, None).await,
            StatusCode::FORBIDDEN,
            "listing request_tool does not list web_read"
        );

        sqlx::query("UPDATE run_loadout SET tools = ? WHERE run_id = ?")
            .bind(r#"["web_read"]"#)
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            post_status_with_run_header(&app, "/web/read", &token, None).await,
            StatusCode::OK
        );
    }

    /// A tree job `job` over the root node `root`, written the way the tree route writes it (the
    /// manifest is a stub: a door must read the `tree_jobs` columns, not parse the manifest).
    async fn seed_tree(state: &AppState, job: &str, root: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES (?, ?, 'g', 'open', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(job)
        .bind(root)
        .execute(&state.pool)
        .await
        .unwrap();
        seed_tree_node(state, root, root, Some(job), None).await;
    }

    /// A node of the tree rooted at `root`, bound to `run` through `work_nodes.run_id` when given.
    async fn seed_tree_node(
        state: &AppState,
        id: &str,
        root: &str,
        job: Option<&str>,
        run: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, ?, 0, 'leaf', 't', 'g', 'running', ?, ?,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(id)
        .bind(root)
        .bind(run.map(|run| run.to_string()))
        .bind(job)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    /// A run key whose run is bound to node `node` of the tree rooted at `root`.
    async fn tree_run_key(state: &AppState, node: &str, root: &str, job: &str) -> String {
        let (id, token) = running_run_with_token(state).await;
        seed_tree_node(state, node, root, Some(job), Some(id)).await;
        token
    }

    async fn status_with_json(app: &Router, method: &str, uri: &str, bearer: &str) -> StatusCode {
        app.clone()
            .oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header("Authorization", format!("Bearer {bearer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// A run bound to a node of tree X is admitted on `/trees/X/branch_start` and refused (403) on
    /// another tree's.
    #[tokio::test]
    async fn tree_run_key_may_start_branches_of_its_own_tree_only() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        seed_tree(&state, "tree-y", "root-y").await;
        let key = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;

        assert_eq!(
            status_with_json(&app, "POST", "/trees/tree-x/branch_start", &key).await,
            StatusCode::OK,
            "its own tree"
        );
        assert_eq!(
            status_with_json(&app, "POST", "/trees/tree-y/branch_start", &key).await,
            StatusCode::FORBIDDEN,
            "another tree"
        );
        assert_eq!(
            status_with_json(&app, "POST", "/trees/no-such-tree/branch_start", &key).await,
            StatusCode::FORBIDDEN,
            "a tree that does not exist"
        );
    }

    /// A run bound to any node of a tree, the root node or a child, reads that tree and its cost.
    #[tokio::test]
    async fn tree_run_key_may_read_its_own_tree_and_cost() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let child = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;
        let (root_run, root) = running_run_with_token(&state).await;
        sqlx::query("UPDATE work_nodes SET run_id = ? WHERE id = 'root-x'")
            .bind(root_run.to_string())
            .execute(&state.pool)
            .await
            .unwrap();

        for key in [&root, &child] {
            for uri in ["/trees/tree-x", "/trees/tree-x/cost"] {
                assert_eq!(
                    status_with_json(&app, "GET", uri, key).await,
                    StatusCode::OK,
                    "{uri}"
                );
            }
        }
    }

    /// The read door opens nothing else: not another tree, not another route under `/trees`, and
    /// nothing for a run bound to no node.
    #[tokio::test]
    async fn tree_run_key_reads_no_other_tree_or_route() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        seed_tree(&state, "tree-y", "root-y").await;
        let bound = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;
        let (_, unbound) = running_run_with_token(&state).await;

        for uri in [
            "/trees/tree-y",
            "/trees/tree-y/cost",
            "/trees/no-such-tree",
            "/trees/tree-x/diff",
            "/trees/tree-x/context-fit",
            "/trees/overview",
        ] {
            assert_eq!(
                status_with_json(&app, "GET", uri, &bound).await,
                StatusCode::FORBIDDEN,
                "{uri} with a run of tree-x"
            );
        }
        for uri in ["/trees/tree-x", "/trees/tree-x/cost"] {
            assert_eq!(
                status_with_json(&app, "GET", uri, &unbound).await,
                StatusCode::FORBIDDEN,
                "{uri} with a run bound to no node"
            );
        }
    }

    async fn seed_run_worktree(state: &AppState, run: i64, project: &str, branch: &str) {
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch,
                                    created_at)
             VALUES ('run', ?, ?, 'C:/p', 'C:/p/wt', ?, '2026-01-01T00:00:00Z')",
        )
        .bind(run)
        .bind(project)
        .bind(branch)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn seed_vcs_ticket(state: &AppState, run: i64) -> i64 {
        sqlx::query(
            "INSERT INTO vcs_requests (op, args, project_id, project_root, origin, run_id, status,
                                       created_at)
             VALUES ('merge', '{}', 'p', 'C:/p', 'run', ?, 'queued', '2026-01-01T00:00:00Z')",
        )
        .bind(run)
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn post_vcs(app: &Router, key: &str, body: serde_json::Value) -> StatusCode {
        app.clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/vcs/requests")
                    .header("Authorization", format!("Bearer {key}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// A tree node's run key queues a merge of its OWN worktree branch and nothing else.
    #[tokio::test]
    async fn tree_run_key_may_queue_a_merge_of_its_own_branch_only() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let (id, key) = running_run_with_token(&state).await;
        seed_tree_node(&state, "leaf-x", "root-x", Some("tree-x"), Some(id)).await;
        seed_run_worktree(&state, id, "p", "tree/x/leaf").await;
        let merge = |project: &str, source: &str| {
            serde_json::json!({
                "project_id": project,
                "operation": { "op": "merge", "source": source, "target": "master" },
            })
        };

        assert_eq!(
            post_vcs(&app, &key, merge("p", "tree/x/leaf")).await,
            StatusCode::OK,
            "its own branch"
        );
        assert_eq!(
            post_vcs(&app, &key, merge("p", "tree/y/other")).await,
            StatusCode::FORBIDDEN,
            "another branch"
        );
        assert_eq!(
            post_vcs(&app, &key, merge("q", "tree/x/leaf")).await,
            StatusCode::FORBIDDEN,
            "another project"
        );
        for operation in [
            serde_json::json!({ "op": "push", "remote": "origin", "branch": "tree/x/leaf" }),
            serde_json::json!({ "op": "branch-delete", "branch": "tree/x/leaf" }),
            serde_json::json!({ "op": "rebase", "branch": "tree/x/leaf", "onto": "master" }),
        ] {
            assert_eq!(
                post_vcs(
                    &app,
                    &key,
                    serde_json::json!({ "project_id": "p", "operation": operation })
                )
                .await,
                StatusCode::FORBIDDEN,
                "an operation other than merge"
            );
        }
        assert_eq!(
            post_vcs(&app, &key, serde_json::json!("not an object")).await,
            StatusCode::FORBIDDEN,
            "a malformed body"
        );
        assert_eq!(
            status_with_json(&app, "POST", "/vcs/requests/7/approve", &key).await,
            StatusCode::FORBIDDEN,
            "another vcs route"
        );
    }

    /// A plain run (bound to no node) and a node whose worktree is gone get nothing; a tree node
    /// reads only the tickets its own run submitted.
    #[tokio::test]
    async fn vcs_door_needs_a_node_binding_and_a_live_worktree_and_reads_own_tickets_only() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let (loose, loose_key) = running_run_with_token(&state).await;
        seed_run_worktree(&state, loose, "p", "feat/loose").await;
        let body = serde_json::json!({
            "project_id": "p",
            "operation": { "op": "merge", "source": "feat/loose", "target": "master" },
        });
        assert_eq!(
            post_vcs(&app, &loose_key, body.clone()).await,
            StatusCode::FORBIDDEN,
            "a run bound to no node"
        );

        let (id, key) = running_run_with_token(&state).await;
        seed_tree_node(&state, "leaf-x", "root-x", Some("tree-x"), Some(id)).await;
        seed_run_worktree(&state, id, "p", "tree/x/leaf").await;
        sqlx::query("UPDATE worktrees SET removed_at = '2026-01-02T00:00:00Z' WHERE owner_id = ?")
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        let removed = serde_json::json!({
            "project_id": "p",
            "operation": { "op": "merge", "source": "tree/x/leaf", "target": "master" },
        });
        assert_eq!(
            post_vcs(&app, &key, removed).await,
            StatusCode::FORBIDDEN,
            "a removed worktree"
        );

        let own = seed_vcs_ticket(&state, id).await;
        let foreign = seed_vcs_ticket(&state, loose).await;
        assert_eq!(
            status_with_json(&app, "GET", &format!("/vcs/requests/{own}"), &key).await,
            StatusCode::OK,
            "its own ticket"
        );
        assert_eq!(
            status_with_json(&app, "GET", &format!("/vcs/requests/{foreign}"), &key).await,
            StatusCode::FORBIDDEN,
            "another run's ticket"
        );
        assert_eq!(
            status_with_json(&app, "GET", &format!("/vcs/requests/{own}"), &loose_key).await,
            StatusCode::FORBIDDEN,
            "a run bound to no node"
        );
        assert_eq!(
            status_with_json(&app, "GET", &format!("/vcs/requests/{own}/wait"), &key).await,
            StatusCode::FORBIDDEN,
            "the wait route stays closed"
        );
    }

    /// The root node's own run (the agent that was told to call `tree_branch_start` and
    /// `node_close`) is bound to the root node, whose `tree_job_id` may be the job itself: it is a
    /// node of its tree like any other.
    #[tokio::test]
    async fn the_root_nodes_run_key_may_start_branches_and_close_the_root() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        let (id, key) = running_run_with_token(&state).await;
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES ('tree-x', 'root-x', 'g', 'open', '{}', '2026-01-01T00:00:00Z',
                     '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        seed_tree_node(&state, "root-x", "root-x", None, Some(id)).await;

        assert_eq!(
            status_with_json(&app, "POST", "/trees/tree-x/branch_start", &key).await,
            StatusCode::OK
        );
        assert_eq!(
            status_with_json(&app, "POST", "/nodes/root-x/close", &key).await,
            StatusCode::OK
        );
    }

    /// A tree run closes and updates ITS OWN node, and no node of another tree.
    #[tokio::test]
    async fn tree_run_key_may_close_and_update_its_own_node_only() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        seed_tree(&state, "tree-y", "root-y").await;
        let key = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;

        assert_eq!(
            status_with_json(&app, "POST", "/nodes/leaf-x/close", &key).await,
            StatusCode::OK,
            "close its own node"
        );
        assert_eq!(
            status_with_json(&app, "PATCH", "/nodes/leaf-x", &key).await,
            StatusCode::OK,
            "update its own node"
        );
        assert_eq!(
            status_with_json(&app, "POST", "/nodes/root-y/close", &key).await,
            StatusCode::FORBIDDEN,
            "close a node of another tree"
        );
        assert_eq!(
            status_with_json(&app, "PATCH", "/nodes/root-y", &key).await,
            StatusCode::FORBIDDEN,
            "update a node of another tree"
        );
        assert_eq!(
            status_with_json(&app, "POST", "/nodes/no-such-node/close", &key).await,
            StatusCode::FORBIDDEN,
            "close a node that does not exist"
        );
    }

    /// A run bound to a node of kind `orchestrator` reaches `POST /nodes`; the handler then pins
    /// the parent to that node.
    #[tokio::test]
    async fn an_orchestrator_run_key_may_post_nodes() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let key = tree_run_key(&state, "orch-x", "root-x", "tree-x").await;
        sqlx::query("UPDATE work_nodes SET kind = 'orchestrator' WHERE id = 'orch-x'")
            .execute(&state.pool)
            .await
            .unwrap();

        assert_eq!(
            status_with_json(&app, "POST", "/nodes", &key).await,
            StatusCode::OK
        );
        assert_eq!(
            status_with_json(&app, "GET", "/nodes/active", &key).await,
            StatusCode::FORBIDDEN,
            "only POST /nodes opens, the listing stays closed"
        );
    }

    /// A leaf cannot open nodes.
    #[tokio::test]
    async fn a_leaf_run_key_may_not_post_nodes() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let key = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;

        assert_eq!(
            status_with_json(&app, "POST", "/nodes", &key).await,
            StatusCode::FORBIDDEN
        );
    }

    /// A run bound to no node never opens nodes, whatever its bearer.
    #[tokio::test]
    async fn a_run_key_bound_to_no_node_may_not_post_nodes() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let (_, unbound) = running_run_with_token(&state).await;

        assert_eq!(
            status_with_json(&app, "POST", "/nodes", &unbound).await,
            StatusCode::FORBIDDEN
        );
    }

    /// A run bound to no node (an ordinary run, or a node row that points at another run) gets none
    /// of this: the binding is the credential. Also pins "nothing else": a tree run still cannot
    /// create a tree, open a node, or list the active ones.
    #[tokio::test]
    async fn a_run_key_bound_to_no_node_stays_refused_on_tree_and_node_routes() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let (_, unbound) = running_run_with_token(&state).await;

        for (method, uri) in [
            ("POST", "/trees/tree-x/branch_start"),
            ("POST", "/nodes/root-x/close"),
            ("PATCH", "/nodes/root-x"),
        ] {
            assert_eq!(
                status_with_json(&app, method, uri, &unbound).await,
                StatusCode::FORBIDDEN,
                "{method} {uri} with a run bound to no node"
            );
        }

        let bound = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;
        for (method, uri) in [
            ("POST", "/trees"),
            ("POST", "/nodes"),
            ("GET", "/nodes/active"),
        ] {
            assert_eq!(
                status_with_json(&app, method, uri, &bound).await,
                StatusCode::FORBIDDEN,
                "{method} {uri} stays outside a tree run's reach"
            );
        }
    }

    /// The pending-queue routes are owner-level: a tree-run key, bound to its own tree or not, is
    /// refused on the listing and on the mover, while the owner token passes.
    #[tokio::test]
    async fn the_queue_routes_refuse_a_tree_run_key_and_admit_the_owner() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        seed_tree(&state, "tree-x", "root-x").await;
        let bound = tree_run_key(&state, "leaf-x", "root-x", "tree-x").await;
        let (_, unbound) = running_run_with_token(&state).await;

        for key in [&bound, &unbound] {
            for (method, uri) in [
                ("GET", "/trees/queue"),
                ("POST", "/trees/tree-x/queue_move"),
                ("POST", "/trees/tree-other/queue_move"),
            ] {
                assert_eq!(
                    status_with_json(&app, method, uri, key).await,
                    StatusCode::FORBIDDEN,
                    "{method} {uri} with a run key"
                );
            }
        }

        for (method, uri) in [
            ("GET", "/trees/queue"),
            ("POST", "/trees/tree-x/queue_move"),
        ] {
            assert_eq!(
                status_with_json(&app, method, uri, "owner-token").await,
                StatusCode::OK,
                "{method} {uri} with the owner token"
            );
        }
    }

    /// `read_context` is a loadout door like `request_tool`: a run key reaches it only while the
    /// run's own `run_loadout` row lists the tool, and listing another tool opens nothing.
    #[tokio::test]
    async fn loadout_a_run_key_reaches_read_context_only_with_a_listing_row() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        let (id, token) = running_run_with_token(&state).await;
        let uri = "/context/read";

        assert_eq!(
            post_status_with_run_header(&app, uri, &token, None).await,
            StatusCode::FORBIDDEN,
            "no run_loadout row"
        );

        list_loadout(&state, id, r#"["request_tool"]"#).await;
        assert_eq!(
            post_status_with_run_header(&app, uri, &token, None).await,
            StatusCode::FORBIDDEN,
            "a row that lists only request_tool"
        );

        sqlx::query("UPDATE run_loadout SET tools = ? WHERE run_id = ?")
            .bind(r#"["read_context"]"#)
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            post_status_with_run_header(&app, uri, &token, None).await,
            StatusCode::OK,
            "a row that lists read_context"
        );
        assert_eq!(
            post_status_with_run_header(&app, "/loadout/tool-requests", &token, None).await,
            StatusCode::FORBIDDEN,
            "listing read_context does not list request_tool"
        );
    }

    #[tokio::test]
    async fn loadout_a_team_key_reaches_request_tool_only_for_its_own_listed_node() {
        let state = test_state("owner-token").await;
        let app = protected_router(state.clone());
        let token = live_team_run_with_token(&state, "run-a").await;
        let _other = live_team_run_with_token(&state, "run-b").await;
        let uri = "/loadout/tool-requests";

        let own_listed = node_run_of_team_run(&state, "run-a").await;
        list_loadout(&state, own_listed, r#"["request_tool"]"#).await;
        let foreign_listed = node_run_of_team_run(&state, "run-b").await;
        list_loadout(&state, foreign_listed, r#"["request_tool"]"#).await;
        let own_unlisted = node_run_of_team_run(&state, "run-a").await;

        assert_eq!(
            post_status_with_run_header(&app, uri, &token, Some(&own_listed.to_string())).await,
            StatusCode::OK,
            "its own node with a listing row"
        );
        assert_eq!(
            post_status_with_run_header(&app, uri, &token, Some(&foreign_listed.to_string())).await,
            StatusCode::FORBIDDEN,
            "a node of another team run"
        );
        assert_eq!(
            post_status_with_run_header(&app, uri, &token, Some(&own_unlisted.to_string())).await,
            StatusCode::FORBIDDEN,
            "its own node without a row"
        );
        assert_eq!(
            post_status_with_run_header(&app, uri, &token, None).await,
            StatusCode::FORBIDDEN,
            "no run header"
        );
    }

    #[test]
    fn loadout_routes_and_owner_routes_are_in_no_scope_table() {
        // Pins that the tables stay pure and the loadout door is decided elsewhere.
        let run = Scope::Run(7);
        let team = Scope::TeamRun("team-1".to_owned());
        assert!(!permits(&run, &Method::POST, "/loadout/tool-requests"));
        assert!(!permits(&run, &Method::POST, "/web/read"));
        assert!(!permits(&team, &Method::POST, "/loadout/tool-requests"));
        assert!(!permits(&run, &Method::POST, "/context/read"));
        assert!(!permits(&team, &Method::POST, "/context/read"));
        // The owner's listing of an agent's context files is no scoped key's route either.
        assert!(!permits(&run, &Method::GET, "/context-refs/agent/a"));
        assert!(!permits(&team, &Method::GET, "/context-refs/agent/a"));

        let owner_routes = [
            (Method::GET, "/loadout/tools"),
            (Method::POST, "/loadout/tools/1/approve"),
            (Method::POST, "/loadout/tools/1/reject"),
            (Method::POST, "/loadout/tools/1/revoke"),
            (Method::POST, "/loadout/preview"),
        ];
        for scope in [
            run,
            team,
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            for (method, path) in &owner_routes {
                assert!(!permits(&scope, method, path), "{scope:?} {method} {path}");
            }
        }
        assert!(permits(&Scope::Control, &Method::GET, "/loadout/tools"));
    }

    const ROUTE_FAMILY_CASES: &[(&str, &str)] = &[
        ("GET", "/status"),
        ("GET", "/health/readout"),
        ("POST", "/backup"),
        ("GET", "/autopilot/state"),
        ("GET", "/projects"),
        ("GET", "/feed"),
        ("GET", "/runs"),
        ("GET", "/presets"),
        ("POST", "/assistant/message"),
        ("GET", "/proposals"),
        ("POST", "/worktrees/7/release"),
        ("GET", "/shadow-decisions"),
        ("GET", "/scoreboard"),
        ("GET", "/email/cursor"),
        ("GET", "/files"),
        ("POST", HOOK_ROUTE),
        ("POST", POSTTOOLUSE_ROUTE),
        ("GET", "/api-tokens"),
    ];

    #[tokio::test]
    async fn rejects_missing_token() {
        let app = protected_router(test_state("expected-token").await);
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// The outcome-report hook is as unauthenticated without a bearer token as any other route.
    #[tokio::test]
    async fn posttooluse_route_rejects_missing_token() {
        let app = protected_router(test_state("expected-token").await);
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri(POSTTOOLUSE_ROUTE)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn rejects_wrong_token() {
        let app = protected_router(test_state("expected-token").await);
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/secret")
                    .header("Authorization", "Bearer wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A database that cannot be asked must not answer as if the key were wrong: 401 makes a run's
    /// hook block the call. A closed pool stands in for a locked one; an unknown key stays 401, and
    /// a bearer needing no lookup is unaffected.
    #[tokio::test]
    async fn a_database_failure_answers_503_and_an_unknown_token_still_401() {
        async fn status_of(app: &Router, bearer: &str) -> StatusCode {
            app.clone()
                .oneshot(
                    HttpRequest::builder()
                        .uri("/secret")
                        .header("Authorization", format!("Bearer {bearer}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }

        let state = test_state("expected-token").await;
        let (_, run_key) = running_run_with_token(&state).await;
        let app = protected_router(state.clone());

        assert_eq!(
            status_of(&app, "999999.nos_run_unknown").await,
            StatusCode::UNAUTHORIZED
        );
        assert_ne!(status_of(&app, &run_key).await, StatusCode::UNAUTHORIZED);

        state.pool.close().await;
        assert!(try_resolve(&state, &run_key).await.is_err());
        assert_eq!(
            status_of(&app, &run_key).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status_of(&app, "999999.nos_run_unknown").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "with no database, an unknown key cannot be told from a known one"
        );
        assert_eq!(
            status_of(&app, "wrong-token").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status_of(&app, "expected-token").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn rejects_token_prefix() {
        let app = protected_router(test_state("expected-token").await);
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/secret")
                    .header("Authorization", "Bearer expected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn rejects_malformed_scheme() {
        for header in ["expected-token", "bearer expected-token", "Bearer"] {
            let app = protected_router(test_state("expected-token").await);
            let response = app
                .oneshot(
                    HttpRequest::builder()
                        .uri("/secret")
                        .header("Authorization", header)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "header {header:?} should not authenticate"
            );
        }
    }

    #[tokio::test]
    async fn accepts_correct_token() {
        let app = protected_router(test_state("expected-token").await);
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/secret")
                    .header("Authorization", "Bearer expected-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A `worktree` or `shadow` run has a Bash tool and the classifier permits
    /// `echo $NUCLEOS_DAEMON_TOKEN`, so its environment must be assumed published. Its key opens
    /// only the seven run routes.
    #[tokio::test]
    async fn a_run_token_opens_the_gate_route_and_nothing_else() {
        let state = test_state("control-token").await;
        let (_, run_token) = running_run_with_token(&state).await;
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "POST", HOOK_ROUTE, &run_token).await,
            StatusCode::OK,
            "a run must still be able to ask the gate about its own tool call"
        );
        // The blocking wait for a person's answer.
        assert_eq!(
            status_of(&app, "POST", ASK_WAIT_ROUTE, &run_token).await,
            StatusCode::OK,
            "a run must be able to wait for the answer it was told to wait for"
        );
        // Reporting back what the tool call actually did.
        assert_eq!(
            status_of(&app, "POST", POSTTOOLUSE_ROUTE, &run_token).await,
            StatusCode::OK,
            "a run must be able to report the outcome of its own tool call"
        );
        assert_eq!(
            status_of(&app, "POST", FINDING_ROUTE, &run_token).await,
            StatusCode::OK,
            "a run must be able to leave a finding for its own job"
        );
        // 403, not 401: it authenticated. It is simply not allowed to approve anything.
        assert_eq!(
            status_of(&app, "POST", "/proposals/7/approve", &run_token).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(&app, "GET", "/secret", &run_token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// An autonomous run must never reach a job route: each job starts runs, and no brake counts
    /// recursion. This is a pin, not a driver: `Scope::Run` has a small named list and everything
    /// else is refused by construction, so it matters the day somebody widens that list.
    #[tokio::test]
    async fn a_run_token_cannot_ask_for_a_job() {
        let state = test_state("control-token").await;
        let (_, run_token) = running_run_with_token(&state).await;
        let app = protected_router(state);

        // 403 rather than 401: it authenticated, it is just not allowed.
        assert_eq!(
            status_of(&app, "POST", "/jobs", &run_token).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(&app, "GET", "/jobs", &run_token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// The agent catalogue is the owner's: in no scope table. Asserted because an absence does not
    /// fail when it ends.
    #[test]
    fn no_scoped_key_reaches_the_agent_catalogue() {
        for path in ["/agents", "/agents/copywriter"] {
            assert!(!permits(&Scope::Run(1), &Method::GET, path));
            assert!(!permits(
                &Scope::Service(Service::Council),
                &Method::GET,
                path
            ));
            assert!(!permits(
                &Scope::ApiToken(ApiTokenLevel::ReadOnly),
                &Method::GET,
                path
            ));
            assert!(!permits(&Scope::Run(1), &Method::DELETE, path));
        }
    }

    /// A run-creating key may create jobs; the refusals beside it show it is not admin.
    #[tokio::test]
    async fn a_run_creating_api_key_may_ask_for_a_job() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "launcher", ApiTokenLevel::RunCreating).await;
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "POST", "/jobs", &token).await,
            StatusCode::OK,
            "a key that may start runs may ask for the job that starts several"
        );
        assert_eq!(
            status_of(&app, "POST", "/autopilot/kill", &token).await,
            StatusCode::FORBIDDEN,
            "and it is still not an admin key"
        );
    }

    /// A run's environment outlives the run (log, crash dump, surviving child); the key must not.
    #[tokio::test]
    async fn a_run_token_stops_working_when_its_run_stops_running() {
        let state = test_state("control-token").await;
        let (id, run_token) = running_run_with_token(&state).await;
        let app = protected_router(state.clone());

        assert_eq!(
            status_of(&app, "POST", HOOK_ROUTE, &run_token).await,
            StatusCode::OK
        );

        for status in [
            "completed",
            "failed",
            "timed_out",
            "cancelled",
            "interrupted",
        ] {
            sqlx::query("UPDATE runs SET status = ? WHERE id = ?")
                .bind(status)
                .bind(id)
                .execute(&state.pool)
                .await
                .unwrap();
            assert_eq!(
                status_of(&app, "POST", HOOK_ROUTE, &run_token).await,
                StatusCode::UNAUTHORIZED,
                "a {status} run's token must not still open the gate"
            );
        }
    }

    /// A turn of this conversation, running, the way one is while its CLI is alive.
    async fn running_turn_of(state: &AppState, chat_id: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
             VALUES ('x', 'running', 'assistant', ?, '2026-01-01T00:00:00Z')",
        )
        .bind(chat_id)
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// This key names the CONVERSATION and resolves, when presented, to whatever turn of it is
    /// running, not the turn that spawned the CLI.
    #[tokio::test]
    async fn a_chat_key_names_whichever_turn_of_that_conversation_is_running() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-1").await.unwrap();

        let first = running_turn_of(&state, "c-1").await;
        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(first)));

        // The first turn ends and a second begins, down the same living process, presenting the
        // same key. It must now name the second turn — that is the whole point of the family.
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(first)
            .execute(&state.pool)
            .await
            .unwrap();
        let second = running_turn_of(&state, "c-1").await;
        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(second)));
    }

    /// Between turns there is nothing for this key to name, so it authenticates nothing.
    #[tokio::test]
    async fn a_chat_key_authenticates_nothing_between_turns() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-1").await.unwrap();

        assert_eq!(resolve(&state, &key).await, None);

        let turn = running_turn_of(&state, "c-1").await;
        assert!(resolve(&state, &key).await.is_some());

        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = ?")
            .bind(turn)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(resolve(&state, &key).await, None);
    }

    /// Two conversations answering at once must not act as each other.
    #[tokio::test]
    async fn a_chat_key_cannot_reach_another_conversations_turn() {
        let state = test_state("control-token").await;
        let mine = mint_chat_token(&state.pool, "mine").await.unwrap();

        let theirs = running_turn_of(&state, "theirs").await;

        assert_eq!(resolve(&state, &mine).await, None);

        let ours = running_turn_of(&state, "mine").await;
        assert_eq!(resolve(&state, &mine).await, Some(Scope::Run(ours)));
        assert_ne!(ours, theirs);
    }

    /// A dead process leaves its secret in whatever outlived it, so minting replaces rather than adds.
    #[tokio::test]
    async fn minting_a_conversations_key_again_retires_the_one_before_it() {
        let state = test_state("control-token").await;
        let first = mint_chat_token(&state.pool, "c-1").await.unwrap();
        let second = mint_chat_token(&state.pool, "c-1").await.unwrap();
        running_turn_of(&state, "c-1").await;

        assert_ne!(first, second);
        assert_eq!(resolve(&state, &first).await, None);
        assert!(resolve(&state, &second).await.is_some());
    }

    /// This family splits from the right, so a dotted conversation id resolves to itself rather than
    /// to a truncated stranger.
    #[tokio::test]
    async fn a_chat_key_survives_a_conversation_id_with_a_dot_in_it() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "notes.v2").await.unwrap();
        let turn = running_turn_of(&state, "notes.v2").await;

        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(turn)));

        // And the truncation itself must not be a way in: a turn of the conversation the naive
        // split WOULD have named cannot be reached with this key.
        running_turn_of(&state, "notes").await;
        let truncated = format!("chat:notes.{}", key.rsplit_once('.').unwrap().1);
        assert_eq!(resolve(&state, &truncated).await, None);
    }

    /// It resolves to `Scope::Run`, so it inherits that scope's routes and nothing else. Asserted
    /// because turns carrying it DO have Bash, Read and Write and could read their own environment.
    #[tokio::test]
    async fn a_chat_key_opens_the_gate_route_and_nothing_else() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-1").await.unwrap();
        running_turn_of(&state, "c-1").await;
        let app = protected_router(state.clone());

        assert_eq!(
            status_of(&app, "POST", HOOK_ROUTE, &key).await,
            StatusCode::OK
        );
        // 403 not 401: it authenticates as a RUN, and a run may not approve.
        assert_eq!(
            status_of(&app, "POST", "/proposals/7/approve", &key).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(&app, "GET", "/jobs", &key).await,
            StatusCode::FORBIDDEN
        );
    }

    /// Every `runs` row written before migration 0022 has a NULL token, and so does every
    /// orchestrator turn. `NULL` must not be something a caller can match by guessing the shape.
    #[tokio::test]
    async fn a_run_with_no_stored_secret_authenticates_nothing() {
        let state = test_state("control-token").await;
        let id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'worktree', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let app = protected_router(state);

        for guess in [format!("{id}."), format!("{id}.null"), format!("{id}.{id}")] {
            assert_eq!(
                status_of(&app, "POST", HOOK_ROUTE, &guess).await,
                StatusCode::UNAUTHORIZED,
                "{guess:?} must not authenticate"
            );
        }
    }

    #[tokio::test]
    async fn a_token_naming_a_run_that_does_not_exist_authenticates_nothing() {
        let state = test_state("control-token").await;
        let app = protected_router(state);

        for bogus in ["999.secret", "abc.secret", "-1.secret", ".", "0.0"] {
            assert_eq!(
                status_of(&app, "POST", HOOK_ROUTE, bogus).await,
                StatusCode::UNAUTHORIZED,
                "{bogus:?} must not authenticate"
            );
        }
    }

    /// One run's key must not open another run's, even though both are live and both are runs.
    #[tokio::test]
    async fn one_runs_token_does_not_become_anothers() {
        let state = test_state("control-token").await;
        let (first_id, first_token) = running_run_with_token(&state).await;
        let (second_id, _) = running_run_with_token(&state).await;
        assert_ne!(first_id, second_id);

        let forged = format!("{second_id}.{}", first_token.split_once('.').unwrap().1);
        let app = protected_router(state);
        assert_eq!(
            status_of(&app, "POST", HOOK_ROUTE, &forged).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn read_only_is_exactly_the_explicit_read_route_table() {
        let scope = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        for (method, pattern) in READ_ONLY_ROUTES {
            let path = pattern
                .split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        "7"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            assert!(
                permits(&scope, method, &path),
                "{method} {path} should be explicitly readable"
            );
        }
        assert!(!permits(&scope, &Method::GET, "/future-sensitive-route"));
        assert!(!permits(&scope, &Method::POST, "/status"));
    }

    /// A stop report is a read of past rows, so the weakest key reaches it like `GET /runs/{id}`.
    #[test]
    fn a_read_only_api_key_may_read_why_a_run_stopped() {
        let scope = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        assert!(permits(&scope, &Method::GET, "/runs/{id}/stop"));
    }

    /// The router-advice report is a read: the weakest key reaches it over the real middleware, and
    /// the same key still cannot launch a run.
    #[tokio::test]
    async fn a_read_only_key_reads_the_route_report_over_http() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "GET", "/route/report?days=7", &token).await,
            StatusCode::OK
        );
        assert_eq!(
            status_of(&app, "POST", "/route/report", &token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// Against a route template a `{param}` grant covers only the parameterised route, never a
    /// literal sibling the router dispatches separately.
    #[test]
    fn a_param_grant_does_not_cover_a_literal_sibling_route() {
        let reader = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        for sibling in [
            "/assistant/chats",
            "/assistant/search",
            "/assistant/ide-sessions",
            "/assistant/local-model",
            "/assistant/models",
            "/assistant/tools",
            "/assistant/commands",
        ] {
            assert!(
                !permits_route(&reader, &Method::GET, sibling),
                "GET {sibling} must not be granted to a read-only key"
            );
        }

        let council = Scope::Service(Service::Council);
        let team = Scope::TeamRun("run-1".to_owned());
        assert!(permits_route(&council, &Method::GET, "/runs/{id}"));
        assert!(!permits_route(
            &council,
            &Method::GET,
            "/runs/awaiting-approval"
        ));
        for scope in [&council, &team] {
            assert!(permits_route(scope, &Method::GET, "/email/{id}"));
            assert!(!permits_route(scope, &Method::GET, "/email/cursor"));
        }
        // The parameter's name is not part of the grant: only its position is.
        assert!(permits_route(&reader, &Method::GET, "/runs/{run_id}"));
    }

    /// The same, through the real middleware: what reaches `require_token` is the template axum
    /// chose, so the literal siblings are refused while the parameterised routes still answer.
    #[tokio::test]
    async fn a_param_grant_does_not_reach_a_literal_sibling_over_http() {
        let state = test_state("control-token").await;
        let reader = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let council = mint_service_token(&state.pool, Service::Council)
            .await
            .unwrap();
        let team = live_team_run_with_token(&state, "run-1").await;
        let app = protected_router(state);

        for sibling in [
            "/assistant/chats",
            "/assistant/search",
            "/assistant/ide-sessions",
        ] {
            assert_eq!(
                status_of(&app, "GET", sibling, &reader).await,
                StatusCode::FORBIDDEN,
                "{sibling} is not a turn"
            );
        }
        // Listed in its own right for the read-only key, so that one still answers.
        assert_eq!(
            status_of(&app, "GET", "/runs/awaiting-approval", &reader).await,
            StatusCode::OK
        );

        assert_eq!(
            status_of(&app, "GET", "/runs/7", &council).await,
            StatusCode::OK
        );
        assert_eq!(
            status_of(&app, "GET", "/runs/awaiting-approval", &council).await,
            StatusCode::FORBIDDEN
        );
        for key in [&council, &team] {
            assert_eq!(
                status_of(&app, "GET", "/email/7", key).await,
                StatusCode::OK
            );
            assert_eq!(
                status_of(&app, "GET", "/email/cursor", key).await,
                StatusCode::FORBIDDEN
            );
        }
    }

    /// Asked of a real token through the real middleware rather than of `permits`: `permits`
    /// answers about a PATTERN, while a request passes the token store, middleware and axum's
    /// matcher. The same key must NOT be able to cancel the run it can read about.
    #[tokio::test]
    async fn a_read_only_key_reads_a_stop_report_over_http_and_still_cannot_act() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "GET", "/runs/9/stop", &token).await,
            StatusCode::OK,
            "a stop report starts nothing and holds nothing"
        );
        assert_eq!(
            status_of(&app, "POST", "/runs", &token).await,
            StatusCode::FORBIDDEN,
            "and the same key must not be able to launch one"
        );
    }

    /// Sending is Admin-only by construction: `POST /email/send` is in NEITHER table.
    ///
    /// A message leaving under the owner's address is not something a run-creating key bought and
    /// cannot be undone; the email sidecar, which parses MIME from strangers, is the sharpest case.
    /// Table membership is asserted as well as `permits`, since an absence is what a later edit
    /// adds a line to without noticing.
    #[test]
    fn sending_mail_is_out_of_reach_of_every_scope_below_admin() {
        const SEND_ROUTE: &str = "/email/send";

        for scope in [
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::Service(Service::Email),
        ] {
            assert!(
                !permits(&scope, &Method::POST, SEND_ROUTE),
                "{scope:?} must not be able to send mail as the mailbox's owner"
            );
        }

        for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
            assert!(
                permits(&scope, &Method::POST, SEND_ROUTE),
                "{scope:?} acts for the person, and sending is theirs to do"
            );
        }

        assert!(
            !READ_ONLY_ROUTES
                .iter()
                .any(|(_, pattern)| *pattern == SEND_ROUTE),
            "sending is not a read"
        );
        assert!(
            !RUN_CREATING_ROUTES
                .iter()
                .any(|(_, pattern)| *pattern == SEND_ROUTE),
            "sending must not ride in on the permission to start a run"
        );
    }

    /// A queue a read-only key can drive is not a brake.
    ///
    /// Nothing in the crate links `build_router` to these tables. `permits` is default-deny, so a
    /// forgotten route is over-protected; the dangerous edit is adding a line for a route that
    /// should not be graded a read. These assertions pin that, and `/wait` is the likeliest.
    #[tokio::test]
    async fn a_read_only_api_key_may_read_a_vcs_ticket_but_not_queue_work() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "GET", "/vcs/requests", &token).await,
            StatusCode::OK,
            "listing the queue starts nothing and holds no repository"
        );
        assert_eq!(
            status_of(&app, "GET", "/vcs/requests/7", &token).await,
            StatusCode::OK,
            "reading one ticket, likewise"
        );
        assert_eq!(
            status_of(&app, "POST", "/vcs/requests", &token).await,
            StatusCode::FORBIDDEN,
            "submitting an operation to the queue is not a read"
        );
        // Excluded as a judgement, not a category: it reads the same row as `{id}` but holds the
        // connection for up to 45 seconds. Without this, listing it would be a green-suite change.
        assert_eq!(
            status_of(&app, "GET", "/vcs/requests/7/wait", &token).await,
            StatusCode::FORBIDDEN,
            "waiting is a read, but not one worth handing the weakest key a 45s connection for"
        );
    }

    /// The owner's decision on a merge held for a test map change is in no scope table: only the
    /// full-access token reaches it, by default-deny. An agent that could approve its own map
    /// change would defeat the hold.
    #[tokio::test]
    async fn only_the_owner_reaches_the_approve_and_refuse_routes_of_a_paused_merge() {
        let state = test_state("control-token").await;
        let reader = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let team = live_team_run_with_token(&state, "run-1").await;
        let app = protected_router(state);

        for token in [&reader, &team] {
            for path in [
                "/vcs/requests/7/approve",
                "/vcs/requests/7/refuse",
                "/vcs/requests/7/cancel",
            ] {
                assert_eq!(
                    status_of(&app, "POST", path, token).await,
                    StatusCode::FORBIDDEN,
                    "POST {path} must be out of reach of a scoped token"
                );
            }
        }
        for path in [
            "/vcs/requests/{id}/approve",
            "/vcs/requests/{id}/refuse",
            "/vcs/requests/{id}/cancel",
        ] {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &Method::POST, path)
                    && !route_is_listed(RUN_CREATING_ROUTES, &Method::POST, path)
                    && !route_is_listed(TEAM_ROUTES, &Method::POST, path)
                    && !route_is_listed(EMAIL_ROUTES, &Method::POST, path)
                    && !route_is_listed(COUNCIL_ROUTES, &Method::POST, path),
                "POST {path} must stay out of every scope table"
            );
        }
    }

    /// Reading capacity is a read; touching the budget is not.
    ///
    /// `GET /autopilot/budget` is outside this table on purpose, with the kill switch read, as one
    /// control family.
    #[test]
    fn reading_capacity_is_a_read_and_reading_the_budget_is_not() {
        let scope = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        assert!(permits(&scope, &Method::GET, "/concurrency"));
        assert!(!permits(&scope, &Method::GET, "/autopilot/budget"));
    }

    /// Reading the day and reading where the owner stopped are reads; moving the marker is not.
    ///
    /// The POST is outside the table: a read-only key that could mark everything read would hide
    /// the lines the page exists to surface.
    #[test]
    fn the_feed_timeline_and_its_marker_are_reads_and_moving_the_marker_is_not() {
        let scope = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        assert!(permits(&scope, &Method::GET, "/feed/timeline"));
        assert!(permits(&scope, &Method::GET, "/feed/seen"));
        assert!(!permits(&scope, &Method::POST, "/feed/seen"));
        assert!(!route_is_listed(
            RUN_CREATING_ROUTES,
            &Method::POST,
            "/feed/seen"
        ));
    }

    #[tokio::test]
    async fn a_read_only_api_key_is_refused_on_each_privileged_route() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let app = protected_router(state);

        for uri in [
            "/status",
            "/runs/7",
            "/projects/demo/cat",
            "/files",
            "/files/download",
            "/files/search",
        ] {
            assert_eq!(
                status_of(&app, "GET", uri, &token).await,
                StatusCode::OK,
                "GET {uri} is an allowlisted read"
            );
        }
        for (method, uri) in [
            ("POST", "/runs"),
            ("POST", "/webhooks/push"),
            ("POST", "/autopilot/kill"),
            ("POST", "/autopilot/budget"),
            ("POST", "/autopilot/state"),
            ("POST", "/proposals/7/approve"),
            ("POST", "/backups/snapshot.db/restore"),
            ("POST", "/system/storage/compact"),
            ("POST", "/api-tokens"),
            ("GET", "/api-tokens"),
            // Reading the folder is an allowlisted read; changing it is not. A read-only key that
            // could empty somebody's folder would be misnamed.
            ("POST", "/files/folder"),
            ("POST", "/files/upload"),
            ("POST", "/files/move"),
            ("DELETE", "/files"),
            ("GET", "/files/trash"),
            ("POST", "/files/restore"),
            // The browser, including its two reads: they disclose hosts a person has accounts on and
            // sessions open in their name, unlike `GET /web/pages`.
            ("POST", "/browser/open"),
            ("POST", "/browser/act"),
            ("POST", "/browser/look"),
            ("POST", "/browser/revoke"),
            // `/keep` grows the allowlist: reaching it would let a read-only key grant a host
            // permanent access to the profile holding the owner's logins.
            ("POST", "/browser/forget"),
            ("POST", "/browser/handoff"),
            ("POST", "/browser/return"),
            ("POST", "/browser/keep"),
            ("GET", "/browser/sessions"),
            ("GET", "/browser/sites/demo"),
            // Withdrawing a write grant, and the record of what was written with it (which forms
            // the person's identity submitted).
            ("POST", "/browser/readonly"),
            ("GET", "/browser/writes/demo"),
            // The shell's embedded browser: the control token alone registers a CDP address or
            // acks a webview, whatever the key's level.
            ("POST", "/browser/embedded/prepare"),
            ("POST", "/browser/embedded/register"),
            ("POST", "/browser/embedded/tabs/t1/bind"),
            ("DELETE", "/browser/embedded/tabs/t1/bind"),
            ("GET", "/browser/embedded/requests"),
            ("POST", "/browser/embedded/requests/er-1/ack"),
            ("POST", "/browser/embedded/sessions/s1/closed"),
            ("POST", "/browser/embedded/sessions/s1/owner"),
        ] {
            assert_eq!(
                status_of(&app, method, uri, &token).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn a_run_creating_api_key_starts_runs_but_not_admin_actions() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "launcher", ApiTokenLevel::RunCreating).await;
        let app = protected_router(state);

        for uri in ["/runs", "/webhooks/push", "/presets/7/run", "/email/triage"] {
            assert_eq!(
                status_of(&app, "POST", uri, &token).await,
                StatusCode::OK,
                "POST {uri} starts a run"
            );
        }
        for (method, uri) in [
            ("POST", "/autopilot/kill"),
            ("POST", "/autopilot/budget"),
            ("POST", "/autopilot/state"),
            ("POST", "/proposals/7/approve"),
            // It can buy a rooted turn with Bash: see `RUN_CREATING_ROUTES`'s doc.
            ("POST", "/assistant/message"),
            ("POST", "/backups/snapshot.db/restore"),
            ("POST", "/system/storage/compact"),
            ("POST", "/api-tokens"),
            ("GET", "/api-tokens"),
            ("POST", "/files/folder"),
            ("POST", "/files/upload"),
            ("POST", "/files/move"),
            ("DELETE", "/files"),
            ("GET", "/files/trash"),
            ("POST", "/files/restore"),
        ] {
            assert_eq!(
                status_of(&app, method, uri, &token).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_and_revoked_api_keys_authenticate_nothing() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "temporary", ApiTokenLevel::ReadOnly).await;
        let app = protected_router(state.clone());

        assert_eq!(
            status_of(&app, "GET", "/status", "api:missing.unknown").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(&app, "GET", "/status", &token).await,
            StatusCode::OK
        );

        sqlx::query("DELETE FROM api_tokens WHERE name = 'temporary'")
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            status_of(&app, "GET", "/status", &token).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn api_run_and_service_prefixes_do_not_cross_over() {
        let state = test_state("control-token").await;
        let (run_id, run_token) = running_run_with_token(&state).await;
        let service_token = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();
        let api_token = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let app = protected_router(state);

        let run_secret = run_token.split_once('.').unwrap().1;
        let service_secret = service_token.split_once('.').unwrap().1;
        let api_secret = api_token.split_once('.').unwrap().1;
        for forged in [
            format!("{run_id}.{api_secret}"),
            format!("email.{api_secret}"),
            format!("api:reader.{run_secret}"),
            format!("api:reader.{service_secret}"),
        ] {
            assert_eq!(
                status_of(&app, "GET", "/status", &forged).await,
                StatusCode::UNAUTHORIZED,
                "{forged:?}"
            );
        }
    }

    /// The email sidecar's key opens the two routes it builds a URL for, and none of the rest.
    #[tokio::test]
    async fn the_email_sidecars_key_opens_its_two_routes_and_nothing_else() {
        let state = test_state("control-token").await;
        let token = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "GET", "/email/cursor", &token).await,
            StatusCode::OK
        );
        assert_eq!(
            status_of(&app, "POST", "/email/incoming", &token).await,
            StatusCode::OK
        );
        assert_eq!(
            status_of(&app, "POST", "/proposals/7/approve", &token).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(&app, "POST", HOOK_ROUTE, &token).await,
            StatusCode::FORBIDDEN,
            "the gate answers runs, not sidecars"
        );
        // The method is part of the rule: reading the cursor is not writing to it.
        assert_eq!(
            status_of(&app, "POST", "/email/cursor", &token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// The barrier that holds when the other two do not.
    ///
    /// A council seat is refused every action three times over; two depend on cooperation
    /// (`ToolPolicy::McpOnly` being enforced, and the `PreToolUse` hook firing, which a seat with
    /// no working directory may not trigger). This one depends on nothing: `POST /runs` is 403
    /// whatever the model or the CLI did.
    #[tokio::test]
    async fn the_councils_key_reads_and_cannot_start_anything() {
        let state = test_state("control-token").await;
        let token = mint_service_token(&state.pool, Service::Council)
            .await
            .unwrap();
        let app = protected_router(state);

        // What `mcp_tools::COUNCIL_TOOLS` advertises must actually work.
        for path in [
            "/projects",
            "/proposals",
            "/autopilot/budget",
            "/autopilot/kill",
            "/email/queue",
            "/runs/7",
            "/files",
            "/models/latest",
        ] {
            assert_ne!(
                status_of(&app, "GET", path, &token).await,
                StatusCode::FORBIDDEN,
                "a seat must be able to read {path}"
            );
        }

        // And nothing that acts, changes or costs money.
        for (method, path) in [
            ("POST", "/runs"),
            ("POST", "/jobs"),
            ("POST", "/council"),
            ("POST", "/proposals/7/approve"),
            ("POST", "/autopilot/kill"),
            ("POST", "/vcs/requests"),
            ("POST", "/github/requests"),
            ("POST", "/email/send"),
            ("POST", "/email/triage"),
            ("POST", "/web/read"),
            ("POST", "/web/search"),
            ("POST", "/browser/open"),
            ("POST", "/browser/embedded/register"),
            ("GET", "/browser/embedded/requests"),
            ("DELETE", "/files"),
            ("GET", "/files/trash"),
            ("POST", "/files/restore"),
        ] {
            assert_eq!(
                status_of(&app, method, path, &token).await,
                StatusCode::FORBIDDEN,
                "{method} {path}"
            );
        }

        // The gate answers runs, not services — a seat's tool decisions come through its run token.
        assert_eq!(
            status_of(&app, "POST", HOOK_ROUTE, &token).await,
            StatusCode::FORBIDDEN
        );
        // A council cannot convene a council: no brake counts recursion.
        assert_eq!(
            status_of(&app, "GET", "/council", &token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// A fresh daemon replaces the key, so the one a previous daemon's sidecar still holds is dead.
    #[tokio::test]
    async fn minting_a_service_key_again_retires_the_previous_one() {
        let state = test_state("control-token").await;
        let first = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();
        let second = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();
        assert_ne!(first, second);
        let app = protected_router(state);

        assert_eq!(
            status_of(&app, "GET", "/email/cursor", &first).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(&app, "GET", "/email/cursor", &second).await,
            StatusCode::OK
        );
    }

    /// A service name never parses as a run id, which is what lets one prefix pick the right table.
    /// Guessing the other shape must not cross over.
    #[tokio::test]
    async fn a_service_name_and_a_run_id_do_not_cross_over() {
        let state = test_state("control-token").await;
        let (run_id, run_token) = running_run_with_token(&state).await;
        let service_secret = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap()
            .split_once('.')
            .unwrap()
            .1
            .to_owned();
        let app = protected_router(state);

        // The email secret under a run id, and the run secret under the service name.
        let run_secret = run_token.split_once('.').unwrap().1;
        for forged in [
            format!("{run_id}.{service_secret}"),
            format!("email.{run_secret}"),
        ] {
            assert_eq!(
                status_of(&app, "GET", "/email/cursor", &forged).await,
                StatusCode::UNAUTHORIZED,
                "{forged:?}"
            );
        }
        // And a run's key does not become a sidecar's by naming its route.
        assert_eq!(
            status_of(&app, "POST", "/email/incoming", &run_token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// The shell is unaffected — this narrows what a *run* and a *sidecar* hold, not what the
    /// daemon's own key opens.
    #[tokio::test]
    async fn the_control_token_still_reaches_a_route_from_every_family() {
        let state = test_state("control-token").await;
        let app = protected_router(state);

        for (method, uri) in ROUTE_FAMILY_CASES {
            assert_eq!(
                status_of(&app, method, uri, "control-token").await,
                StatusCode::OK,
                "{method} {uri}"
            );
        }
    }

    /// The whole of `TEAM_ROUTES`, asserted entry by entry.
    ///
    /// Entry by entry: the table IS the boundary, so any addition has to walk past this test on
    /// purpose. The negatives below are only a complement and would not catch a `POST /email/send`.
    #[tokio::test]
    async fn a_team_token_reaches_exactly_its_route_table() {
        let state = test_state("control-token").await;
        let token = live_team_run_with_token(&state, "run-1").await;
        let app = protected_router(state);

        for (method, pattern) in TEAM_ROUTES {
            let path = pattern.replace("{id}", "7");
            assert_eq!(
                status_of(&app, method.as_str(), &path, &token).await,
                StatusCode::OK,
                "{method} {path} is on the team's list"
            );
        }
    }

    /// Everything a department must not reach, named one by one.
    ///
    /// Three deliberate groups: the acts (run, job, mail, merge, deleting the owner's folder); the
    /// budget and the kill switch; and the gate, absent from both scopes' tables because
    /// `hooks::pretooluse_decision` validates the body's `run_id` against the token only for
    /// `Scope::Run`, so a second scope there could name somebody else's run.
    #[tokio::test]
    async fn a_team_token_reaches_nothing_outside_its_table() {
        let state = test_state("control-token").await;
        let token = live_team_run_with_token(&state, "run-1").await;
        let app = protected_router(state);

        for (method, path) in [
            ("POST", "/runs"),
            ("POST", "/jobs"),
            ("POST", "/email/send"),
            ("POST", "/vcs/requests"),
            ("POST", "/github/requests"),
            // Why `TEAM_ROUTES` holds PAIRS: `/files` has both GET and DELETE on one path.
            ("DELETE", "/files"),
            // Nor what was deleted from it, nor the way back.
            ("GET", "/files/trash"),
            ("POST", "/files/restore"),
            // A department asks for an action and does not read the queue of them. Same path, other
            // method — the pair-shaped table again.
            ("GET", "/team-actions"),
            ("GET", "/team-recruits"),
            ("GET", "/autopilot/budget"),
            ("GET", "/autopilot/kill"),
            ("GET", "/projects"),
            ("GET", "/runs/7"),
            ("GET", "/proposals"),
            ("GET", "/vcs/requests/7/wait"),
            ("POST", "/hooks/agent-outcome"),
            ("POST", "/hooks/agent-model"),
            ("POST", HOOK_ROUTE),
        ] {
            assert_eq!(
                status_of(&app, method, path, &token).await,
                StatusCode::FORBIDDEN,
                "{method} {path} must be out of a department's reach"
            );
        }
    }

    /// The routes that leave the machine are in NEITHER table, asserted as membership so that
    /// adding one fails here instead of in production (`POST /vcs/requests` included).
    #[test]
    fn the_routes_that_leave_the_machine_are_in_no_scope_table() {
        for (method, path) in [
            (Method::POST, "/github/requests"),
            (Method::POST, "/vcs/requests"),
            (Method::POST, "/email/send"),
        ] {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &method, path)
                    && !route_is_listed(RUN_CREATING_ROUTES, &method, path)
                    && !route_is_listed(TEAM_ROUTES, &method, path)
                    && !route_is_listed(EMAIL_ROUTES, &method, path)
                    && !route_is_listed(COUNCIL_ROUTES, &method, path),
                "{method} {path} must stay out of every scope table"
            );
            assert!(
                !permits(&Scope::Run(7), &method, path),
                "{method} {path} must be unreachable by a run"
            );
            assert!(
                !permits(&Scope::ApiToken(ApiTokenLevel::RunCreating), &method, path),
                "{method} {path} must be unreachable by a run-creating key"
            );
            assert!(
                permits(&Scope::Control, &method, path),
                "{method} {path} must stay reachable by the control token"
            );
        }
    }

    /// The body's `origin` can ask for a rooted assistant turn with Bash, so none of the scoped
    /// route tables may start one. Asserted as membership against someone filing this route beside
    /// `/runs`.
    #[test]
    fn no_key_narrower_than_control_can_speak_to_the_assistant() {
        let (method, path) = (Method::POST, "/assistant/message");
        assert!(
            !route_is_listed(READ_ONLY_ROUTES, &method, path)
                && !route_is_listed(RUN_CREATING_ROUTES, &method, path)
                && !route_is_listed(TEAM_ROUTES, &method, path)
                && !route_is_listed(EMAIL_ROUTES, &method, path)
                && !route_is_listed(COUNCIL_ROUTES, &method, path),
            "{method} {path} must stay out of every scope table"
        );
        for scope in [
            Scope::Run(7),
            Scope::TeamRun("team-1".to_owned()),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            assert!(
                !permits_route(&scope, &method, path),
                "{scope:?} must not reach {method} {path}"
            );
        }
        assert!(permits_route(&Scope::Control, &method, path));
        assert!(permits_route(
            &Scope::ApiToken(ApiTokenLevel::Admin),
            &method,
            path
        ));
    }

    /// Downloading a model is the person's decision, and the agent must not be able to make it.
    ///
    /// The pull routes spend bandwidth and disk (gigabytes) on a name in a request body and are
    /// reachable by the human's own key only: a run reaching them could fill the disk between gate
    /// checks.
    ///
    /// Asserted as MEMBERSHIP: `permits` is default-deny, so the mistake caught is someone later
    /// adding them to a table. `GET` is listed beside `POST` because its harmlessness is the
    /// argument that would get it into `READ_ONLY_ROUTES` next to the route that starts a pull.
    #[test]
    fn the_pull_routes_are_out_of_an_agents_reach() {
        // `size` is here like `GET pull`: harmless-looking, but it reports what this machine has
        // and could hold, and the pull's own refusal consults it.
        for (method, path) in [
            (Method::POST, "/assistant/local-model/pull"),
            (Method::GET, "/assistant/local-model/pull"),
            (Method::GET, "/assistant/local-model/size"),
        ] {
            let method = &method;
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, method, path)
                    && !route_is_listed(RUN_CREATING_ROUTES, method, path)
                    && !route_is_listed(TEAM_ROUTES, method, path)
                    && !route_is_listed(EMAIL_ROUTES, method, path)
                    && !route_is_listed(COUNCIL_ROUTES, method, path),
                "{method} {path} must stay out of every scope table"
            );
            assert!(
                !permits(&Scope::Run(7), method, path),
                "{method} {path} must be unreachable by a run"
            );
            assert!(
                !permits(&Scope::TeamRun("team-1".to_owned()), method, path),
                "{method} {path} must be unreachable by a department"
            );
            assert!(
                !permits(&Scope::ApiToken(ApiTokenLevel::RunCreating), method, path),
                "{method} {path} must be unreachable by a run-creating key"
            );
            assert!(
                permits(&Scope::Control, method, path),
                "{method} {path} must stay reachable by the human's own key"
            );
        }
    }

    /// The complement of the table, asserted as membership so that an edit to either list fails
    /// here rather than in production.
    #[test]
    fn no_team_route_starts_work_and_none_is_the_gate() {
        for (method, pattern) in TEAM_ROUTES {
            assert!(
                !RUN_CREATING_ROUTES
                    .iter()
                    .any(|(other, path)| other == method && path == pattern),
                "{method} {pattern} starts work and must not be a department's to call"
            );
            assert_ne!(
                *pattern, HOOK_ROUTE,
                "the gate answers runs, not departments"
            );
        }
    }

    /// `mcp_tools::TEAM_TOOLS` (what the model is offered) and `TEAM_ROUTES` (what the key reaches)
    /// must cover the same set: a tool offered and refused is a rain of untraceable 403s, and one
    /// refused but permitted is an unexercised boundary.
    ///
    /// The tool-to-route map is hand-written because it lives inside `daemon_client.rs` bodies, and
    /// for `vcs_ticket` it is not a function of the name (`ticket_path(id, wait)` yields one
    /// permitted and one deliberately refused route).
    #[test]
    fn every_team_tool_has_a_route_and_every_team_route_has_a_tool() {
        const TOOL_ROUTES: &[(&str, Method, &str)] = &[
            ("get_email", Method::GET, "/email/{id}"),
            ("get_email_queue", Method::GET, "/email/queue"),
            ("latest_models", Method::GET, "/models/latest"),
            ("list_files", Method::GET, "/files"),
            ("propose_action", Method::POST, "/team-actions"),
            ("propose_teammate", Method::POST, "/team-recruits"),
            ("read_team_file", Method::POST, "/team-files/read"),
            ("report_to_owner", Method::POST, "/team-reports"),
            ("send_team_note", Method::POST, "/team-notes"),
            // The recruit route again, with `suggest_only`: no route of its own.
            ("suggest_model", Method::POST, "/team-recruits"),
            ("web_read", Method::POST, "/web/read"),
            ("web_search", Method::POST, "/web/search"),
        ];

        for (tool, method, path) in TOOL_ROUTES {
            assert!(
                crate::mcp_tools::TEAM_TOOLS.contains(tool),
                "{tool} is mapped here and is not offered to a department"
            );
            assert!(
                permits(&Scope::TeamRun("run-1".to_owned()), method, path),
                "{tool} is offered to a department and its route is refused to one"
            );
        }

        for tool in crate::mcp_tools::TEAM_TOOLS {
            assert!(
                TOOL_ROUTES.iter().any(|(mapped, ..)| mapped == tool),
                "{tool} is offered to a department and this map does not say which route it calls"
            );
        }
        for (method, pattern) in TEAM_ROUTES {
            assert!(
                TOOL_ROUTES
                    .iter()
                    .any(|(_, mapped, path)| mapped == method && path == pattern),
                "{method} {pattern} is reachable by a department and no tool it holds calls it — \
                 either the tool list is short or the route table is long"
            );
        }
    }

    /// The node gate pair is reachable with a run key, and with nothing narrower than the legacy
    /// pair it mirrors: a run asks about, and reports on, its own tool calls.
    #[tokio::test]
    async fn a_run_key_reaches_the_node_gate_routes() {
        let state = test_state("control-token").await;
        let (_, run_token) = running_run_with_token(&state).await;
        let app = protected_router(state);

        for route in [NODE_GATE_ROUTE, NODE_GATE_POST_ROUTE] {
            assert_eq!(
                status_of(&app, "POST", route, &run_token).await,
                StatusCode::OK,
                "a run must reach {route} with its own key"
            );
            assert!(permits(&Scope::Run(1), &Method::POST, route));
            assert!(!permits(&Scope::Run(1), &Method::GET, route));
            assert_eq!(
                status_of(&app, "POST", route, "not-a-key").await,
                StatusCode::UNAUTHORIZED,
                "{route} still needs a token"
            );
        }
    }

    /// Pins that the run token stays at its seven named routes, as `Scope::Run`'s doc claims.
    #[test]
    fn a_run_token_still_reaches_exactly_the_hook_route() {
        let run = Scope::Run(1);
        assert!(permits(&run, &Method::POST, HOOK_ROUTE));
        assert!(permits(&run, &Method::POST, ASK_WAIT_ROUTE));
        assert!(permits(&run, &Method::POST, POSTTOOLUSE_ROUTE));
        assert!(permits(&run, &Method::POST, FINDING_ROUTE));
        assert!(permits(&run, &Method::POST, VERIFY_ROUTE));
        assert!(permits(&run, &Method::POST, VERIFY_STATUS_ROUTE));
        assert!(permits(&run, &Method::POST, WORKFLOW_RECORD_ROUTE));

        for (method, pattern) in TEAM_ROUTES {
            assert!(
                !permits(&run, method, pattern),
                "a run token must not have inherited {method} {pattern}"
            );
        }
        for (method, pattern) in READ_ONLY_ROUTES {
            assert!(!permits(&run, method, pattern));
        }
    }

    /// A run waits for machine capacity here after the gate allowed. POST only, literal path.
    #[test]
    fn a_run_token_reaches_the_admission_route() {
        let run = Scope::Run(1);
        assert!(permits(&run, &Method::POST, ADMIT_ROUTE));
        for method in [Method::GET, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(!permits(&run, &method, ADMIT_ROUTE), "{method}");
        }
        assert!(!permits(&run, &Method::POST, "/hooks/admit/other"));
    }

    /// The claim routes a run's key reaches: by POST and by literal path only, like `/verify`.
    /// `/tasks/session` is deliberately not one of them: only a person's session registers itself,
    /// a run is a holder by its own id.
    #[test]
    fn a_run_key_reaches_the_task_routes_and_not_the_session_registry() {
        let run = Scope::Run(1);
        for route in TASK_ROUTES {
            assert!(permits(&run, &Method::POST, route), "POST {route}");
            for method in [Method::GET, Method::PUT, Method::PATCH, Method::DELETE] {
                assert!(!permits(&run, &method, route), "{method} {route}");
            }
        }
        assert!(!permits(&run, &Method::POST, "/tasks/session"));
        assert!(!permits(&run, &Method::POST, "/tasks/claim/1"));
        assert!(!permits(&run, &Method::GET, "/projects/alpha/tasks"));
        assert!(!permits(&run, &Method::POST, "/projects/alpha/tasks/claim"));
        for scope in [
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::TeamRun("t".to_owned()),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
        ] {
            for route in TASK_ROUTES {
                assert!(
                    !permits(&scope, &Method::POST, route),
                    "{scope:?} reached {route}"
                );
            }
        }
    }

    /// The run key reaches the two verify routes and the workflow record route, by POST only (the
    /// status route takes a body so one literal path grants it).
    #[test]
    fn a_run_key_reaches_the_verify_routes() {
        let run = Scope::Run(1);
        for route in [VERIFY_ROUTE, VERIFY_STATUS_ROUTE, WORKFLOW_RECORD_ROUTE] {
            assert!(permits(&run, &Method::POST, route), "POST {route}");
            for method in [Method::GET, Method::PUT, Method::PATCH, Method::DELETE] {
                assert!(!permits(&run, &method, route), "{method} {route}");
            }
        }
        // Literal paths only: nothing underneath them is granted.
        assert!(!permits(&run, &Method::POST, "/verify/other"));
        assert!(!permits(&run, &Method::POST, "/verify/status/1"));
        assert!(!permits(&run, &Method::POST, "/workflow/records/1"));
    }

    /// A plain worktree run's box is pre-approved for `verify`, `verify_status` and `record` only;
    /// the launch and work-node tool doors stay shut to its key.
    #[test]
    fn a_run_key_is_refused_on_the_routes_a_plain_worktree_runs_box_may_not_use() {
        let run = Scope::Run(1);
        for (method, route) in [
            (Method::POST, "/runs"),
            (Method::GET, "/runs"),
            (Method::POST, "/jobs"),
            (Method::GET, "/jobs"),
            (Method::POST, "/nodes/open"),
            (Method::POST, "/verify/box/beat"),
        ] {
            assert!(!permits(&run, &method, route), "{method} {route}");
        }
    }

    /// Ordering a verification spends the machine's CPU, so the keys that are read-only or
    /// scoped to a department or a service never get it. Nor do they get the workflow record
    /// route: none of them has a worktree to file a record against.
    #[test]
    fn read_only_and_team_keys_cannot_reach_verify() {
        let refused = [
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::TeamRun("t".to_owned()),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
        ];
        for scope in &refused {
            for route in [VERIFY_ROUTE, VERIFY_STATUS_ROUTE, WORKFLOW_RECORD_ROUTE] {
                for method in [Method::GET, Method::POST] {
                    assert!(
                        !permits(scope, &method, route),
                        "{scope:?} reached {method} {route}"
                    );
                }
            }
        }
    }

    /// The person's own notes are in no route table, so default-deny leaves them to the two
    /// non-table-bound scopes. Checked against paths so a mistaken table entry fails here. (The
    /// module's own name is avoided: a source scan forbids other files from mentioning it.)
    #[test]
    fn the_brain_routes_are_reachable_by_the_owner_alone() {
        let routes = [
            (Method::GET, "/owner-notes"),
            (Method::POST, "/owner-notes"),
            (Method::GET, "/owner-notes/search"),
            (Method::GET, "/owner-notes/graph"),
            (Method::GET, "/owner-notes/by-target"),
            (Method::GET, "/owner-notes/review"),
            (Method::GET, "/owner-notes/7"),
            (Method::GET, "/owner-notes/7/related"),
            (Method::PATCH, "/owner-notes/7"),
            (Method::POST, "/owner-notes/7/links"),
            (Method::DELETE, "/owner-notes/links/3"),
            (Method::POST, "/owner-notes/7/teach"),
            (Method::GET, "/brain/folders"),
            (Method::POST, "/brain/folders"),
            (Method::PATCH, "/brain/folders/7"),
            (Method::DELETE, "/brain/folders/7"),
            (Method::POST, "/brain/folders/7/move-contents"),
            (Method::PUT, "/brain/folders/7/agent-visible"),
            (Method::PUT, "/brain/folders/7/text"),
            (Method::GET, "/brain/folders/7/events"),
            (Method::PATCH, "/owner-notes/7/folder"),
            (Method::PATCH, "/knowledge/7/folder"),
            (Method::POST, "/knowledge/7/restore"),
            (Method::GET, "/capture-requests"),
            (Method::POST, "/capture-requests/7/dismiss"),
            (Method::POST, "/capture-requests/7/answer"),
            (Method::GET, "/themes"),
            (Method::GET, "/themes/7"),
            (Method::POST, "/themes/7/accept"),
            (Method::POST, "/themes/7/synthesise"),
            (Method::POST, "/themes/7/refuse"),
            (Method::POST, "/themes/7/rename"),
            (Method::POST, "/themes/7/merge"),
            (Method::POST, "/themes/7/members"),
            (Method::DELETE, "/themes/7/members/note/3"),
            (Method::GET, "/config/distiller-sources"),
            (Method::POST, "/config/distiller-sources"),
            (Method::POST, "/distill/chats/ingest"),
            (Method::GET, "/config/capture"),
            (Method::POST, "/config/capture"),
            (Method::GET, "/capture-digests"),
        ];
        let refused = [
            Scope::Run(1),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::TeamRun("t".to_owned()),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ];
        for (method, path) in &routes {
            for scope in &refused {
                assert!(
                    !permits(scope, method, path),
                    "{scope:?} reached {method} {path}"
                );
            }
            assert!(
                permits(&Scope::Control, method, path),
                "Control: {method} {path}"
            );
            assert!(
                permits(&Scope::ApiToken(ApiTokenLevel::Admin), method, path),
                "Admin: {method} {path}"
            );
        }

        // And by template: no scope table grants any of them, so a grant added later to a
        // table that matches templates cannot reach the notes by accident either.
        const TEMPLATES: &[(Method, &str)] = &[
            (Method::GET, "/owner-notes"),
            (Method::POST, "/owner-notes"),
            (Method::GET, "/owner-notes/search"),
            (Method::GET, "/owner-notes/graph"),
            (Method::GET, "/owner-notes/by-target"),
            (Method::GET, "/owner-notes/review"),
            (Method::GET, "/owner-notes/{id}"),
            (Method::GET, "/owner-notes/{id}/related"),
            (Method::PATCH, "/owner-notes/{id}"),
            (Method::POST, "/owner-notes/{id}/links"),
            (Method::DELETE, "/owner-notes/links/{link_id}"),
            (Method::POST, "/owner-notes/{id}/teach"),
            (Method::GET, "/brain/folders"),
            (Method::POST, "/brain/folders"),
            (Method::PATCH, "/brain/folders/{id}"),
            (Method::DELETE, "/brain/folders/{id}"),
            (Method::POST, "/brain/folders/{id}/move-contents"),
            (Method::PUT, "/brain/folders/{id}/agent-visible"),
            (Method::PUT, "/brain/folders/{id}/text"),
            (Method::GET, "/brain/folders/{id}/events"),
            (Method::PATCH, "/owner-notes/{id}/folder"),
            (Method::PATCH, "/knowledge/{id}/folder"),
            (Method::GET, "/themes"),
            (Method::GET, "/themes/{id}"),
            (Method::POST, "/themes/{id}/accept"),
            (Method::POST, "/themes/{id}/synthesise"),
            (Method::POST, "/themes/{id}/refuse"),
            (Method::POST, "/themes/{id}/rename"),
            (Method::POST, "/themes/{id}/merge"),
            (Method::POST, "/themes/{id}/members"),
            (Method::DELETE, "/themes/{id}/members/{kind}/{member_id}"),
        ];
        for (method, pattern) in TEMPLATES {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, method, pattern)
                    && !route_is_listed(RUN_CREATING_ROUTES, method, pattern)
                    && !route_is_listed(TEAM_ROUTES, method, pattern)
                    && !route_is_listed(EMAIL_ROUTES, method, pattern)
                    && !route_is_listed(COUNCIL_ROUTES, method, pattern),
                "{method} {pattern} is in a scope table; the owner's notes are owner-only"
            );
        }
    }

    #[test]
    fn a_run_key_reaches_the_findings_door_and_no_other_knowledge_route() {
        let run = Scope::Run(7);
        assert!(permits(&run, &Method::POST, "/knowledge/findings"));
        for (method, path) in [
            (Method::GET, "/knowledge/findings"),
            (Method::POST, "/knowledge"),
            (Method::POST, "/knowledge/recall"),
            (Method::GET, "/knowledge"),
        ] {
            assert!(!permits(&run, &method, path), "{method} {path}");
        }
        for scope in [
            Scope::TeamRun("team-1".to_owned()),
            Scope::Service(Service::Council),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            assert!(!permits(&scope, &Method::POST, "/knowledge/findings"));
        }
        assert!(permits(
            &Scope::Control,
            &Method::POST,
            "/knowledge/findings"
        ));
    }

    /// The area routes are in no scope table: only the owner reaches them.
    #[test]
    fn the_area_routes_are_the_owners_alone() {
        for (method, path) in [
            (Method::GET, "/areas"),
            (Method::POST, "/areas"),
            (Method::GET, "/areas/coding"),
            (Method::PUT, "/agents/a/area"),
        ] {
            for scope in [
                Scope::Run(7),
                Scope::ApiToken(ApiTokenLevel::ReadOnly),
                Scope::ApiToken(ApiTokenLevel::RunCreating),
                Scope::Service(Service::Email),
                Scope::Service(Service::Council),
                Scope::TeamRun("team-1".to_owned()),
            ] {
                assert!(!permits(&scope, &method, path), "{scope:?} {method} {path}");
            }
            assert!(permits(&Scope::Control, &method, path), "{method} {path}");
        }
    }

    /// Approving a ticket's paths lifts `self-governing-file` (#483): a run that could call this
    /// would grant itself.
    #[test]
    fn approving_a_tickets_paths_is_the_owners_alone() {
        let route = "/projects/p/tasks/1/approve-paths";

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::TeamRun("team-1".to_owned()),
        ] {
            assert!(!permits(&scope, &Method::POST, route), "{scope:?}");
        }
        for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
            assert!(permits(&scope, &Method::POST, route), "{scope:?}");
        }
    }

    /// Approving a sibling merge (#691) is the same grant shape: a run that could call this would
    /// authorize its own merge.
    #[test]
    fn approving_a_tickets_merges_is_the_owners_alone() {
        let route = "/projects/p/tasks/1/approve-merges";

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::TeamRun("team-1".to_owned()),
        ] {
            assert!(!permits(&scope, &Method::POST, route), "{scope:?}");
        }
        for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
            assert!(permits(&scope, &Method::POST, route), "{scope:?}");
        }
    }

    /// Resolving a ticket closes it whoever holds it: a run that could call this would close
    /// tickets it never held.
    #[test]
    fn resolving_a_ticket_is_the_owners_alone() {
        let route = "/projects/p/tasks/1/resolve";

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::TeamRun("team-1".to_owned()),
        ] {
            assert!(!permits(&scope, &Method::POST, route), "{scope:?}");
        }
        for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
            assert!(permits(&scope, &Method::POST, route), "{scope:?}");
        }
    }

    /// This route is owner-only by omission from every scoped route table; this test holds that
    /// omission in place.
    #[test]
    fn the_run_trace_is_the_owners_alone() {
        let route = "/runs/7/knowledge";

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::TeamRun("team-1".to_owned()),
        ] {
            assert!(!permits(&scope, &Method::GET, route), "{scope:?}");
        }

        for scope in [Scope::Control, Scope::ApiToken(ApiTokenLevel::Admin)] {
            assert!(permits(&scope, &Method::GET, route), "{scope:?}");
        }
    }

    /// The fence stays a read: seeing a boundary is not permission to cross it.
    #[test]
    fn reading_the_write_boundary_stays_a_read() {
        assert!(permits(
            &Scope::ApiToken(ApiTokenLevel::ReadOnly),
            &Method::GET,
            "/projects/7/ownership"
        ));
    }

    /// A settings document holds shortcuts, accounts and gate commands, so `/settings*` is the owner's, reads
    /// included. Safe today by being in no table; this is what says no to filing the reads beside the others.
    #[test]
    fn settings_routes_are_in_no_scope_table() {
        let routes: [(Method, &str, &str); 8] = [
            (Method::GET, "/settings", "/settings"),
            (
                Method::GET,
                "/settings/{scope}/{name}",
                "/settings/machine/verify",
            ),
            (
                Method::PUT,
                "/settings/{scope}/{name}",
                "/settings/machine/verify",
            ),
            (
                Method::GET,
                "/settings/{scope}/{name}/history",
                "/settings/machine/verify/history",
            ),
            (
                Method::POST,
                "/settings/{scope}/{name}/rollback/{version}",
                "/settings/machine/verify/rollback/2",
            ),
            (
                Method::GET,
                "/settings/{scope}/{name}",
                "/settings/project:p1/autopilot",
            ),
            (
                Method::PUT,
                "/settings/{scope}/{name}",
                "/settings/project:p1/automations",
            ),
            (
                Method::GET,
                "/settings/{scope}/{name}",
                "/settings/project:p1/automations",
            ),
        ];
        for (method, pattern, path) in &routes {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, method, pattern)
                    && !route_is_listed(RUN_CREATING_ROUTES, method, pattern)
                    && !route_is_listed(TEAM_ROUTES, method, pattern)
                    && !route_is_listed(EMAIL_ROUTES, method, pattern)
                    && !route_is_listed(COUNCIL_ROUTES, method, pattern),
                "{method} {pattern} must stay out of every scope table"
            );
            for scope in [
                Scope::Run(7),
                Scope::ApiToken(ApiTokenLevel::ReadOnly),
                Scope::ApiToken(ApiTokenLevel::RunCreating),
            ] {
                assert!(
                    !permits(&scope, method, path),
                    "{scope:?} must not reach {method} {path}"
                );
            }
            for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
                assert!(
                    permits(&scope, method, path),
                    "{scope:?} must reach {method} {path}"
                );
            }
        }
    }

    /// The live view of a browser session is pixels of a page the agent is driving, so it is the
    /// owner's to watch and nobody else's. It stays out of ordinary scope tables, while an owner
    /// device reaches it through the explicit `browser` owner segment.
    #[test]
    fn the_live_view_is_in_no_scope_table() {
        const LIVE_ROUTE: &str = "/browser/sessions/{id}/live";

        assert!(
            !route_is_listed(READ_ONLY_ROUTES, &Method::GET, LIVE_ROUTE)
                && !route_is_listed(RUN_CREATING_ROUTES, &Method::GET, LIVE_ROUTE)
                && !route_is_listed(TEAM_ROUTES, &Method::GET, LIVE_ROUTE)
                && !route_is_listed(EMAIL_ROUTES, &Method::GET, LIVE_ROUTE)
                && !route_is_listed(COUNCIL_ROUTES, &Method::GET, LIVE_ROUTE),
            "the live screen must stay out of every scope table"
        );

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::TeamRun("team-1".to_owned()),
        ] {
            assert!(
                !permits(&scope, &Method::GET, "/browser/sessions/7/live"),
                "{scope:?} must not watch a browser session's screen"
            );
        }

        for scope in [Scope::Control, Scope::ApiToken(ApiTokenLevel::Admin)] {
            assert!(
                permits(&scope, &Method::GET, "/browser/sessions/7/live"),
                "{scope:?} is the owner and may watch"
            );
        }

        assert!(owner_permits(&Method::GET, LIVE_ROUTE));
        for level in [
            ApiTokenLevel::ReadOnly,
            ApiTokenLevel::RunCreating,
            ApiTokenLevel::Admin,
        ] {
            assert!(
                !remote_device_permits(level, &Method::GET, LIVE_ROUTE),
                "a non-owner {level:?} device must not watch the live browser"
            );
        }
    }

    /// The fleet tree streams the commands and file text of every local agent session, so it is the
    /// owner's to read and nobody else's. Safe today by being in no table; this is what says no to
    /// filing any of the three beside the other `/fleet/...` reads (`/fleet/exclusions` IS listed,
    /// for the read-only key, because it only describes the shape of the fleet).
    #[test]
    fn the_fleet_stream_transcripts_and_pins_are_in_no_scope_table() {
        const ROUTES: [(Method, &str); 4] = [
            (Method::GET, "/fleet/live"),
            (Method::GET, "/fleet/nodes/{id}/transcript"),
            (Method::POST, "/fleet/pins/{root_id}"),
            (Method::DELETE, "/fleet/pins/{root_id}"),
        ];
        for (method, route) in &ROUTES {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, method, route)
                    && !route_is_listed(RUN_CREATING_ROUTES, method, route)
                    && !route_is_listed(TEAM_ROUTES, method, route)
                    && !route_is_listed(EMAIL_ROUTES, method, route)
                    && !route_is_listed(COUNCIL_ROUTES, method, route)
                    && !route_is_listed(CHANNEL_ROUTES, method, route),
                "{method} {route} must stay out of every scope table"
            );
        }

        let concrete = [
            (Method::GET, "/fleet/live"),
            (Method::GET, "/fleet/nodes/claude-code%3Aabc/transcript"),
            (Method::POST, "/fleet/pins/claude-code%3Aabc"),
            (Method::DELETE, "/fleet/pins/claude-code%3Aabc"),
        ];
        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
            Scope::TeamRun("team-1".to_owned()),
        ] {
            for (method, path) in &concrete {
                assert!(
                    !permits(&scope, method, path),
                    "{scope:?} must not reach {method} {path}"
                );
            }
        }
        for scope in [Scope::Control, Scope::ApiToken(ApiTokenLevel::Admin)] {
            for (method, path) in &concrete {
                assert!(
                    permits(&scope, method, path),
                    "{scope:?} is the owner: {method} {path}"
                );
            }
        }
    }

    /// The same, through the real middleware: a read-only key is refused with 403 and the owner is
    /// not.
    #[tokio::test]
    async fn the_fleet_routes_refuse_a_read_only_key_over_http() {
        let state = test_state("control-token").await;
        let reader = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let admin = stored_api_token(&state, "boss", ApiTokenLevel::Admin).await;
        let app = protected_router(state);

        for (method, uri) in [
            ("GET", "/fleet/live"),
            ("GET", "/fleet/nodes/claude-code%3Aabc/transcript"),
            ("POST", "/fleet/pins/claude-code%3Aabc"),
            ("DELETE", "/fleet/pins/claude-code%3Aabc"),
        ] {
            assert_eq!(
                status_of(&app, method, uri, &reader).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}"
            );
            assert_eq!(
                status_of(&app, method, uri, "control-token").await,
                StatusCode::OK,
                "{method} {uri}"
            );
            assert_eq!(
                status_of(&app, method, uri, &admin).await,
                StatusCode::OK,
                "{method} {uri}"
            );
        }
    }

    /// Onboarding a project is the owner's: the POST sets the gate command and writes an executable
    /// hook into a folder it may be told the name of, and the GET serves the rules' gate, which
    /// `GET /projects/{id}/rules` has always kept to Admin. Safe today by being in no table, and
    /// this is what says no to filing either beside the `/projects/{id}/…` reads.
    #[test]
    fn onboarding_a_project_is_in_no_scope_table() {
        const ONBOARD_ROUTE: &str = "/projects/{id}/onboard";
        for method in [Method::GET, Method::POST] {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &method, ONBOARD_ROUTE)
                    && !route_is_listed(RUN_CREATING_ROUTES, &method, ONBOARD_ROUTE)
                    && !route_is_listed(TEAM_ROUTES, &method, ONBOARD_ROUTE)
                    && !route_is_listed(EMAIL_ROUTES, &method, ONBOARD_ROUTE)
                    && !route_is_listed(COUNCIL_ROUTES, &method, ONBOARD_ROUTE),
                "{method} {ONBOARD_ROUTE} must stay out of every scope table"
            );
            for scope in [
                Scope::Run(7),
                Scope::ApiToken(ApiTokenLevel::ReadOnly),
                Scope::ApiToken(ApiTokenLevel::RunCreating),
            ] {
                assert!(
                    !permits(&scope, &method, "/projects/7/onboard"),
                    "{scope:?} must not reach {method} {ONBOARD_ROUTE}"
                );
            }
            assert!(permits(
                &Scope::ApiToken(ApiTokenLevel::Admin),
                &method,
                "/projects/7/onboard"
            ));
        }
    }

    /// Placing a workflow's files is the owner's: the POSTs write files that govern what every
    /// agent in the project does — skills, cockpits, the pipeline itself — and the preview GET names
    /// them with their hashes. Safe today by being in no table, and this says no to filing the GET
    /// beside the `/projects/{id}/…` reads or the sync beside `/vcs/land`, which a run may call.
    #[test]
    fn placing_a_workflows_files_is_in_no_scope_table() {
        for (method, route, concrete) in [
            (
                Method::GET,
                "/projects/{id}/workflows/{name}/materialize",
                "/projects/7/workflows/dev/materialize",
            ),
            (
                Method::POST,
                "/projects/{id}/workflows/{name}/materialize",
                "/projects/7/workflows/dev/materialize",
            ),
            (Method::POST, "/workflows/sync", "/workflows/sync"),
        ] {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &method, route)
                    && !route_is_listed(RUN_CREATING_ROUTES, &method, route)
                    && !route_is_listed(TEAM_ROUTES, &method, route)
                    && !route_is_listed(EMAIL_ROUTES, &method, route)
                    && !route_is_listed(COUNCIL_ROUTES, &method, route),
                "{method} {route} must stay out of every scope table"
            );
            for scope in [
                Scope::Run(7),
                Scope::ApiToken(ApiTokenLevel::ReadOnly),
                Scope::ApiToken(ApiTokenLevel::RunCreating),
            ] {
                assert!(
                    !permits(&scope, &method, concrete),
                    "{scope:?} must not reach {method} {route}"
                );
            }
            assert!(permits(
                &Scope::ApiToken(ApiTokenLevel::Admin),
                &method,
                concrete
            ));
        }
    }

    /// A project's commands are the owner's, to read and to run. The run route spawns a process of
    /// the project's choosing; the **listing** is out of the table too, being the same class as
    /// `GET /projects/{id}/rules` (Admin's) and a map of which commands an agent may run.
    ///
    /// Membership, not a request: default-deny keeps them safe unless someone files them beside
    /// the `/projects/{id}/…` reads that share their prefix.
    #[test]
    fn a_projects_commands_are_in_no_scope_table() {
        for (method, pattern) in [
            (Method::GET, "/projects/{id}/commands"),
            (Method::POST, "/projects/{id}/commands"),
            (Method::DELETE, "/projects/{id}/commands/{command_id}"),
            (Method::POST, "/projects/{id}/commands/{command_id}/run"),
        ] {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &method, pattern)
                    && !route_is_listed(RUN_CREATING_ROUTES, &method, pattern)
                    && !route_is_listed(TEAM_ROUTES, &method, pattern)
                    && !route_is_listed(EMAIL_ROUTES, &method, pattern)
                    && !route_is_listed(COUNCIL_ROUTES, &method, pattern),
                "{method} {pattern} must stay out of every scope table"
            );
        }

        // Asked as a request: a run's key opens exactly the safety gate, so `runnable_by` is not
        // the only barrier.
        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            assert!(
                !permits(&scope, &Method::POST, "/projects/7/commands/1/run"),
                "{scope:?} must not be able to run a project's commands"
            );
        }
        assert!(permits(
            &Scope::Control,
            &Method::POST,
            "/projects/7/commands/1/run"
        ));
    }

    /// The reach a project declares for itself is the owner's, and nobody else's.
    ///
    /// These twelve routes are the only way into the four `project/policy.rs` tables (what worktrees
    /// may run unattended, what the GitHub manager and git queue may do, where a landing may go).
    /// **They are a live autonomy control:** the hook reads them per decision with no cache, so one
    /// `allow` row written through `POST /projects/{id}/shell-rules` binds the next tool call of
    /// every in-flight run, and a key that could write one could rewrite its own authority.
    ///
    /// Membership, not a request: default-deny keeps them safe unless someone files the GETs beside
    /// the `/projects/{id}/…` reads sharing their prefix.
    ///
    /// `Scope::Run` alone would prove nothing (a fixed `match`, no table), so the `ReadOnly` and
    /// `RunCreating` levels, which do read `READ_ONLY_ROUTES`, are checked too.
    #[test]
    fn a_projects_declared_reach_is_in_no_scope_table() {
        const DECLARED_REACH: &[(Method, &str)] = &[
            (Method::GET, "/projects/{id}/shell-rules"),
            (Method::POST, "/projects/{id}/shell-rules"),
            (Method::DELETE, "/projects/{id}/shell-rules"),
            (Method::GET, "/projects/{id}/github-ops"),
            (Method::POST, "/projects/{id}/github-ops"),
            (Method::DELETE, "/projects/{id}/github-ops"),
            (Method::GET, "/projects/{id}/land-targets"),
            (Method::POST, "/projects/{id}/land-targets"),
            (Method::DELETE, "/projects/{id}/land-targets"),
            (Method::GET, "/projects/{id}/git-ops"),
            (Method::POST, "/projects/{id}/git-ops"),
            (Method::DELETE, "/projects/{id}/git-ops"),
        ];

        for (method, pattern) in DECLARED_REACH {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, method, pattern)
                    && !route_is_listed(RUN_CREATING_ROUTES, method, pattern)
                    && !route_is_listed(TEAM_ROUTES, method, pattern)
                    && !route_is_listed(EMAIL_ROUTES, method, pattern)
                    && !route_is_listed(COUNCIL_ROUTES, method, pattern),
                "{method} {pattern} decides what a project's runs may do unattended and must stay \
                 out of every scope table"
            );
        }

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            for (method, pattern) in DECLARED_REACH {
                let path = pattern.replace("{id}", "7");
                assert!(
                    !permits(&scope, method, &path),
                    "{scope:?} must not reach {method} {path}"
                );
            }
        }

        // The reads beside them stay reads.
        assert!(permits(
            &Scope::ApiToken(ApiTokenLevel::ReadOnly),
            &Method::GET,
            "/projects/7/readings"
        ));
    }

    /// The analytics reads are reads: a read-only key reaches all three, and only with GET.
    #[test]
    fn analytics_reads_are_open_to_a_read_only_key() {
        let reader = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        for path in ["/analytics", "/analytics/quota", "/projects/7/analytics"] {
            assert!(permits(&reader, &Method::GET, path), "GET {path}");
            assert!(!permits(&reader, &Method::POST, path), "POST {path}");
        }
    }

    /// Both pipeline reads are reads, GET only.
    #[test]
    fn analytics_pipeline_is_on_the_read_only_allowlist() {
        let reader = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        for path in ["/analytics/pipeline", "/projects/7/analytics/pipeline"] {
            assert!(permits(&reader, &Method::GET, path), "GET {path}");
            assert!(!permits(&reader, &Method::POST, path), "POST {path}");
        }
    }

    /// The devtime reads are reads; marking a finding writes `devtime_feedback` and refreshing prices
    /// rewrites `nucleos-models.yaml`, so both stay in no table and `permits`' default-deny leaves
    /// them to Admin and the control token.
    #[test]
    fn devtime_reads_are_open_to_a_read_only_key_and_the_mark_is_in_no_table() {
        let reader = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        for path in [
            "/analytics/devtime",
            "/analytics/devtime/findings",
            "/analytics/devtime/actions",
            "/analytics/devtime/actions/shadow",
            "/projects/7/analytics/devtime",
            "/projects/7/analytics/devtime/findings",
            "/analytics/devtime/metrics",
            "/analytics/devtime/tasks",
            "/projects/7/analytics/devtime/metrics",
            "/projects/7/analytics/devtime/tasks",
        ] {
            assert!(permits(&reader, &Method::GET, path), "GET {path}");
        }
        for method in [Method::PUT, Method::DELETE] {
            let path = "/analytics/devtime/tasks/s1/overrides";
            assert!(!permits(&reader, &method, path), "{method} {path}");
        }
        for path in [
            "/analytics/devtime/actions/shadow/3/verdict",
            "/analytics/devtime/actions/inject/D3/promote",
        ] {
            assert!(!permits(&reader, &Method::POST, path), "POST {path}");
        }
        assert!(!permits(
            &reader,
            &Method::POST,
            "/analytics/devtime/findings/k1/mark"
        ));
        assert!(!permits(
            &reader,
            &Method::POST,
            "/analytics/devtime/prices/refresh"
        ));
        for path in [
            "/analytics/devtime/findings/{key}/mark",
            "/analytics/devtime/prices/refresh",
            "/analytics/devtime/actions/shadow/{id}/verdict",
            "/analytics/devtime/actions/{action}/{rule}/promote",
        ] {
            let method = Method::POST;
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &method, path)
                    && !route_is_listed(RUN_CREATING_ROUTES, &method, path)
                    && !route_is_listed(TEAM_ROUTES, &method, path)
                    && !route_is_listed(EMAIL_ROUTES, &method, path)
                    && !route_is_listed(COUNCIL_ROUTES, &method, path),
                "POST {path} must stay out of every scope table"
            );
        }
    }

    /// `GET /projects/{id}/github-repo` (project id to `owner/name`) is in no scope table.
    ///
    /// Its confidentiality delta is zero, since `cat?path=.git/config` already hands a `ReadOnly`
    /// key the same `origin` URL. The grant is withheld because it has no use: the route names the
    /// repository `POST /github/requests` is sent to, and that route LEAVES THE MACHINE, so a key
    /// that may not reach GitHub has no use for the address. Its only caller is the page
    /// (`Scope::Control`), and the table is deliberately not "every GET".
    ///
    /// Membership, not a request: default-deny keeps it safe unless someone files it beside the
    /// `/projects/{id}/…` reads it shares a prefix with, on the `cat` reasoning above.
    /// Do not fold the repo name into `ProjectSummary` or `branches` (both are read-only listed):
    /// that would grant it by accident.
    #[test]
    fn the_repository_a_project_points_at_is_in_no_scope_table() {
        const REPO: &str = "/projects/{id}/github-repo";

        assert!(
            !route_is_listed(READ_ONLY_ROUTES, &Method::GET, REPO)
                && !route_is_listed(RUN_CREATING_ROUTES, &Method::GET, REPO)
                && !route_is_listed(TEAM_ROUTES, &Method::GET, REPO)
                && !route_is_listed(EMAIL_ROUTES, &Method::GET, REPO)
                && !route_is_listed(COUNCIL_ROUTES, &Method::GET, REPO),
            "this names the repository a call that leaves the machine would be sent, and no scoped \
             key may make that call"
        );

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            assert!(
                !permits(&scope, &Method::GET, "/projects/7/github-repo"),
                "{scope:?} must not reach GET /projects/7/github-repo"
            );
        }

        // The two that act for the person do reach it, so the exclusion is a boundary.
        for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
            assert!(
                permits(&scope, &Method::GET, "/projects/7/github-repo"),
                "{scope:?} opens the page this fact is for"
            );
        }

        // `github-ops`, the other half of this page's reading of the remote, is out of every
        // table too.
        assert!(!permits(
            &Scope::ApiToken(ApiTokenLevel::ReadOnly),
            &Method::GET,
            "/projects/7/github-ops"
        ));
    }

    /// `GET /github/declarable-ops` (compiled constants, no project id) is in no scope table.
    ///
    /// It discloses nothing, but the grant would buy nobody anything: its only use is the twelve
    /// policy routes a scoped key is refused, and the table is deliberately not "every GET".
    ///
    /// Membership, not a request: default-deny keeps it safe unless someone files a GET of
    /// constants in `READ_ONLY_ROUTES` because it plainly discloses nothing.
    /// The list would give a holder the exact vocabulary to aim at the policy routes;
    /// `GET /assistant/tools` is its twin and is in no table either.
    #[test]
    fn the_declarable_ops_catalogue_is_in_no_scope_table() {
        // `/vcs/declarable-ops` is the git twin, in no table for the same reason.
        const CATALOGUES: &[&str] = &["/github/declarable-ops", "/vcs/declarable-ops"];

        for catalogue in CATALOGUES {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &Method::GET, catalogue)
                    && !route_is_listed(RUN_CREATING_ROUTES, &Method::GET, catalogue)
                    && !route_is_listed(TEAM_ROUTES, &Method::GET, catalogue)
                    && !route_is_listed(EMAIL_ROUTES, &Method::GET, catalogue)
                    && !route_is_listed(COUNCIL_ROUTES, &Method::GET, catalogue),
                "the catalogue explains routes no scoped key may reach, so no scoped key needs it"
            );

            for scope in [
                Scope::Run(7),
                Scope::ApiToken(ApiTokenLevel::ReadOnly),
                Scope::ApiToken(ApiTokenLevel::RunCreating),
            ] {
                assert!(
                    !permits(&scope, &Method::GET, catalogue),
                    "{scope:?} must not reach GET {catalogue}"
                );
            }

            // And the two that act for the person do reach it, which is the half that makes the
            // exclusion a boundary rather than a route nobody can open.
            for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
                assert!(
                    permits(&scope, &Method::GET, catalogue),
                    "{scope:?} opens the page these constants are for"
                );
            }
        }
    }

    /// A project's workflows are the owner's, to read and to change.
    ///
    /// Nine routes, all out of every table, reads included: a workflow is the instructions an agent
    /// is given, so a run reading it reads its own supervision and one writing it could switch the
    /// review node off. The library listing maps every workflow on the machine.
    ///
    /// Membership, not a request: default-deny keeps them safe unless someone files the GETs beside
    /// the `/projects/{id}/…` reads that share their prefix.
    #[test]
    fn a_projects_workflows_are_in_no_scope_table() {
        for (method, pattern) in [
            (Method::GET, "/workflows/library"),
            (Method::GET, "/projects/{id}/workflows"),
            (Method::POST, "/projects/{id}/workflows"),
            (Method::DELETE, "/projects/{id}/workflows/{name}"),
            (Method::POST, "/projects/{id}/workflows/{name}/eject"),
            (Method::POST, "/projects/{id}/workflows/{name}/update"),
            (Method::GET, "/projects/{id}/workflows/{name}/diff"),
            (Method::GET, "/projects/{id}/workflows/{name}/graph"),
            (Method::GET, "/projects/{id}/workflows/{name}/consent"),
            (Method::POST, "/projects/{id}/workflows/{name}/nodes/{node}"),
            (Method::POST, "/projects/{id}/workflows/adopt"),
            // The editor's doors: each touches a project's copy of a workflow, so none is for a
            // scoped key.
            (Method::GET, "/projects/{id}/workflows/{name}/graph/source"),
            (
                Method::POST,
                "/projects/{id}/workflows/{name}/graph/validate",
            ),
            (Method::PUT, "/projects/{id}/workflows/{name}/graph"),
            (Method::POST, "/projects/{id}/workflows/new"),
            (Method::POST, "/projects/{id}/workflows/{name}/copy-to-edit"),
            // The only routes that write into the library every project reads its workflows from.
            (Method::POST, "/workflows/{name}/publish"),
            (Method::POST, "/projects/{id}/workflows/{name}/publish"),
            // Reads a path nobody has vouched for (see `detect.rs`); only the person's own key may
            // point this daemon at an arbitrary folder.
            (Method::GET, "/projects/detect"),
        ] {
            assert!(
                !route_is_listed(READ_ONLY_ROUTES, &method, pattern)
                    && !route_is_listed(RUN_CREATING_ROUTES, &method, pattern)
                    && !route_is_listed(TEAM_ROUTES, &method, pattern)
                    && !route_is_listed(EMAIL_ROUTES, &method, pattern)
                    && !route_is_listed(COUNCIL_ROUTES, &method, pattern),
                "{method} {pattern} must stay out of every scope table"
            );
        }

        // Asked as a request: ejecting writes a whole bundle into the project's folder.
        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            assert!(
                !permits(&scope, &Method::POST, "/projects/7/workflows/harness/eject"),
                "{scope:?} must not be able to eject a project's workflow"
            );
            assert!(
                !permits(&scope, &Method::GET, "/projects/7/workflows"),
                "{scope:?} must not be able to read which workflows a project uses"
            );
        }
        assert!(permits(
            &Scope::Control,
            &Method::POST,
            "/projects/7/workflows/harness/eject"
        ));
    }

    /// A department's key is the longest-lived one, so it most needs the death rule.
    #[tokio::test]
    async fn a_team_token_stops_working_when_its_run_stops_being_live() {
        let state = test_state("control-token").await;
        let token = live_team_run_with_token(&state, "run-1").await;
        let app = protected_router(state.clone());

        for live in crate::team::LIVE_STATES {
            sqlx::query("UPDATE team_runs SET state = ? WHERE id = 'run-1'")
                .bind(live)
                .execute(&state.pool)
                .await
                .unwrap();
            assert_eq!(
                status_of(&app, "GET", "/files", &token).await,
                StatusCode::OK,
                "a {live} run's specialists still need their key"
            );
        }

        for terminal in crate::team::TERMINAL_STATES {
            sqlx::query("UPDATE team_runs SET state = ? WHERE id = 'run-1'")
                .bind(terminal)
                .execute(&state.pool)
                .await
                .unwrap();
            assert_eq!(
                status_of(&app, "GET", "/files", &token).await,
                StatusCode::UNAUTHORIZED,
                "a {terminal} run's token must not still open anything"
            );
        }
    }

    /// Credential families share one `resolve`; a secret presented under another family's shape
    /// must authenticate nothing.
    #[tokio::test]
    async fn the_four_token_families_do_not_cross_over() {
        let state = test_state("control-token").await;
        let team_token = live_team_run_with_token(&state, "run-1").await;
        let (run_id, run_token) = running_run_with_token(&state).await;
        let api_token = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let service_token = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();

        let team_secret = team_token.split_once('.').unwrap().1.to_owned();
        let run_secret = run_token.split_once('.').unwrap().1.to_owned();
        let api_secret = api_token.split_once('.').unwrap().1.to_owned();
        let service_secret = service_token.split_once('.').unwrap().1.to_owned();
        let app = protected_router(state);

        for forged in [
            // The team's own secret worn as each of the other three shapes.
            format!("{run_id}.{team_secret}"),
            format!("api:reader.{team_secret}"),
            format!("email.{team_secret}"),
            // Each of the other three worn as the team's.
            format!("team:run-1.{run_secret}"),
            format!("team:run-1.{api_secret}"),
            format!("team:run-1.{service_secret}"),
            // A team id that exists is not enough, and one that does not is not a way in either.
            "team:run-1.".to_owned(),
            "team:nope.secret".to_owned(),
            "team:.secret".to_owned(),
        ] {
            assert_eq!(
                status_of(&app, "GET", "/files", &forged).await,
                StatusCode::UNAUTHORIZED,
                "{forged:?} must not authenticate"
            );
        }

        // The real one still resolves, so the loop refuses forgeries rather than everything.
        assert_eq!(
            status_of(&app, "GET", "/files", &team_token).await,
            StatusCode::OK
        );
    }

    /// One department's key must not open another's, even though both are live and both are teams.
    #[tokio::test]
    async fn one_team_runs_token_does_not_become_anothers() {
        let state = test_state("control-token").await;
        let first = live_team_run_with_token(&state, "run-1").await;
        live_team_run_with_token(&state, "run-2").await;

        let forged = format!("team:run-2.{}", first.split_once('.').unwrap().1);
        let app = protected_router(state);
        assert_eq!(
            status_of(&app, "GET", "/files", &forged).await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// The scope names the caller, which `web.rs` relies on and which distinguishes it from `Service`.
    #[tokio::test]
    async fn the_scope_carries_which_run_is_calling() {
        let state = test_state("control-token").await;
        let token = live_team_run_with_token(&state, "run-1").await;
        assert_eq!(
            resolve(&state, &token).await,
            Some(Scope::TeamRun("run-1".to_owned()))
        );
    }

    #[tokio::test]
    async fn an_admin_api_key_reaches_everything_control_reaches() {
        let state = test_state("control-token").await;
        let token = stored_api_token(&state, "administrator", ApiTokenLevel::Admin).await;
        let app = protected_router(state);

        for (method, uri) in ROUTE_FAMILY_CASES {
            assert_eq!(
                status_of(&app, method, uri, &token).await,
                status_of(&app, method, uri, "control-token").await,
                "{method} {uri}"
            );
        }
    }

    /// Every minted family carries `nos_<kind>_` in the secret half, and the redactor recognises
    /// each one without help.
    #[tokio::test]
    async fn every_minted_key_carries_the_prefix_and_is_redacted_whole() {
        let state = test_state("control-token").await;
        let (run, run_secret) = mint_run_token(42);
        let (api, api_secret) = mint_api_token("deploy-bot");
        let (team, team_secret) = mint_team_token("tr-1");
        let service = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();
        let chat = mint_chat_token(&state.pool, "c-1").await.unwrap();
        let control = mint_secret("ctl");

        assert!(run.starts_with("42.nos_run_"), "{run}");
        assert!(api.starts_with("api:deploy-bot.nos_api_"), "{api}");
        assert!(team.starts_with("team:tr-1.nos_team_"), "{team}");
        assert!(service.starts_with("email.nos_svc_"), "{service}");
        assert!(chat.starts_with("chat:c-1.nos_chat_"), "{chat}");
        assert!(control.starts_with("nos_ctl_"), "{control}");
        for secret in [&run_secret, &api_secret, &team_secret] {
            assert!(secret.starts_with(SECRET_PREFIX), "{secret}");
            assert!(
                !secret.contains('.'),
                "the separator must stay unambiguous: {secret}"
            );
        }

        for key in [&run, &api, &team, &service, &chat, &control] {
            let redacted = crate::governance::redact::redact_secrets(&format!("leaked {key} here"));
            assert!(
                redacted.contains("[SECRET:nucleos-token]"),
                "{key} was not redacted: {redacted}"
            );
            let secret = key.rsplit('.').next().unwrap();
            assert!(!redacted.contains(secret), "{redacted}");
        }
    }

    /// A bare 32-alphanumeric secret stored without the prefix must still resolve to its scope, for
    /// every family.
    #[tokio::test]
    async fn keys_minted_before_the_prefix_still_resolve() {
        let bare = "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6";
        assert_eq!(bare.len(), 32);

        // The control token, unprefixed.
        let state = test_state(bare).await;
        assert_eq!(resolve(&state, bare).await, Some(Scope::Control));

        // A run.
        let (run_id, _) = running_run_with_token(&state).await;
        sqlx::query("UPDATE runs SET token = ? WHERE id = ?")
            .bind(bare)
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            resolve(&state, &format!("{run_id}.{bare}")).await,
            Some(Scope::Run(run_id))
        );

        // An API key.
        sqlx::query(
            "INSERT INTO api_tokens (name, token, access_level, created_at)
             VALUES ('old-bot', ?, 'read-only', '2026-01-01T00:00:00Z')",
        )
        .bind(bare)
        .execute(&state.pool)
        .await
        .unwrap();
        assert_eq!(
            resolve(&state, &format!("api:old-bot.{bare}")).await,
            Some(Scope::ApiToken(ApiTokenLevel::ReadOnly))
        );

        // A team run.
        live_team_run_with_token(&state, "tr-old").await;
        sqlx::query("UPDATE team_runs SET token = ? WHERE id = 'tr-old'")
            .bind(bare)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            resolve(&state, &format!("team:tr-old.{bare}")).await,
            Some(Scope::TeamRun("tr-old".to_owned()))
        );

        // A sidecar's key.
        sqlx::query("INSERT OR REPLACE INTO service_tokens (name, token) VALUES ('email', ?)")
            .bind(bare)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            resolve(&state, &format!("email.{bare}")).await,
            Some(Scope::Service(Service::Email))
        );

        // A conversation's key.
        sqlx::query("INSERT OR REPLACE INTO chat_tokens (chat_id, token) VALUES ('c-old', ?)")
            .bind(bare)
            .execute(&state.pool)
            .await
            .unwrap();
        let turn = running_turn_of(&state, "c-old").await;
        assert_eq!(
            resolve(&state, &format!("chat:c-old.{bare}")).await,
            Some(Scope::Run(turn))
        );

        // A bare row does not answer to the marker glued on.
        assert_eq!(
            resolve(&state, &format!("{run_id}.nos_run_{bare}")).await,
            None
        );
    }

    /// Marks a turn finished, the way its `result` does.
    async fn finish_turn(state: &AppState, run_id: i64) {
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    /// A background task the turn `launcher` started and that is still `running`.
    async fn live_task_of(state: &AppState, chat_id: &str, launcher: i64, tool_use_id: &str) {
        sqlx::query(
            "INSERT INTO chat_tasks (chat_id, launched_by_run_id, tool_use_id, kind, status, started_at)
             VALUES (?, ?, ?, 'background_agent', 'running', '2026-01-01T00:00:00Z')",
        )
        .bind(chat_id)
        .bind(launcher)
        .bind(tool_use_id)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    /// After the launching turn's `result`, the task's calls present the conversation's key and
    /// are attributed to the launcher. Each test uses its own chat id (the registry is process-wide).
    #[tokio::test]
    async fn a_chat_key_reaches_a_live_task_after_its_turn_ends() {
        let state = test_state("control-token").await;
        let chat = "live-task-reaches-chat";
        let key = mint_chat_token(&state.pool, chat).await.unwrap();
        let turn = running_turn_of(&state, chat).await;
        live_task_of(&state, chat, turn, "toolu_live").await;
        let _held = crate::assistant_types::hold_process_serving(chat, turn);
        finish_turn(&state, turn).await;

        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(turn)));
    }

    /// A task that ended, or whose process is gone, opens nothing. The row alone is not enough:
    /// one can be written `running` after its process died.
    #[tokio::test]
    async fn a_chat_key_stops_reaching_a_task_once_it_ends() {
        let state = test_state("control-token").await;
        let chat = "live-task-ends-chat";
        let key = mint_chat_token(&state.pool, chat).await.unwrap();
        let turn = running_turn_of(&state, chat).await;
        live_task_of(&state, chat, turn, "toolu_ends").await;
        let held = crate::assistant_types::hold_process_serving(chat, turn);
        finish_turn(&state, turn).await;
        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(turn)));

        for ended in ["completed", "failed", "stopped", "orphaned"] {
            sqlx::query("UPDATE chat_tasks SET status = ? WHERE chat_id = ?")
                .bind(ended)
                .bind(chat)
                .execute(&state.pool)
                .await
                .unwrap();
            assert_eq!(resolve(&state, &key).await, None, "a {ended} task");
        }

        sqlx::query("UPDATE chat_tasks SET status = 'running' WHERE chat_id = ?")
            .bind(chat)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(turn)));
        drop(held);
        assert_eq!(
            resolve(&state, &key).await,
            None,
            "a `running` row with no live process vouches for nothing"
        );
    }

    /// Between turns, with nothing launched, the key opens no door.
    #[tokio::test]
    async fn a_chat_key_opens_nothing_when_the_chat_has_no_live_task() {
        let state = test_state("control-token").await;
        let chat = "no-live-task-chat";
        let key = mint_chat_token(&state.pool, chat).await.unwrap();
        let turn = running_turn_of(&state, chat).await;
        let _held = crate::assistant_types::hold_process_serving(chat, turn);
        finish_turn(&state, turn).await;

        assert_eq!(resolve(&state, &key).await, None);
    }

    /// A turn that is running is what the process is doing now, so it wins over an older task.
    #[tokio::test]
    async fn a_running_turn_takes_precedence_over_a_live_task() {
        let state = test_state("control-token").await;
        let chat = "running-beats-task-chat";
        let key = mint_chat_token(&state.pool, chat).await.unwrap();
        let first = running_turn_of(&state, chat).await;
        live_task_of(&state, chat, first, "toolu_first").await;
        let _held = crate::assistant_types::hold_process_serving(chat, first);
        finish_turn(&state, first).await;
        let second = running_turn_of(&state, chat).await;

        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(second)));
    }

    /// Another conversation's task is not reachable with this one's key, and a row that names a
    /// launcher belonging to another conversation is ignored even when this chat's process is held.
    #[tokio::test]
    async fn a_chat_key_cannot_reach_another_conversations_task() {
        let state = test_state("control-token").await;
        let (mine, theirs) = ("task-isolation-mine", "task-isolation-theirs");
        let my_key = mint_chat_token(&state.pool, mine).await.unwrap();
        let their_turn = running_turn_of(&state, theirs).await;
        live_task_of(&state, theirs, their_turn, "toolu_theirs").await;
        let _their_process = crate::assistant_types::hold_process_serving(theirs, their_turn);
        finish_turn(&state, their_turn).await;
        assert_eq!(resolve(&state, &my_key).await, None);

        live_task_of(&state, mine, their_turn, "toolu_crossed").await;
        let _my_process = crate::assistant_types::hold_process_serving(mine, their_turn);
        assert_eq!(
            resolve(&state, &my_key).await,
            None,
            "the launcher belongs to another conversation"
        );
    }

    /// The secret is compared before any state is read, so a live task answers a wrong one nothing.
    #[tokio::test]
    async fn a_wrong_secret_reaches_no_live_task() {
        let state = test_state("control-token").await;
        let chat = "wrong-secret-task-chat";
        let key = mint_chat_token(&state.pool, chat).await.unwrap();
        let turn = running_turn_of(&state, chat).await;
        live_task_of(&state, chat, turn, "toolu_secret").await;
        let _held = crate::assistant_types::hold_process_serving(chat, turn);
        finish_turn(&state, turn).await;

        assert_eq!(
            resolve(&state, &format!("chat:{chat}.nos_chat_wrong")).await,
            None
        );
        assert_eq!(resolve(&state, &key).await, Some(Scope::Run(turn)));
    }

    /// The IDE verify switch writes `.mcp.json` and a Claude Code approval into the project's
    /// worktrees, so it is the owner's alone. Membership, not a request: default-deny keeps it safe
    /// unless someone files it beside the `/projects/{id}/...` reads.
    #[test]
    fn switching_ide_verify_is_in_no_scope_table() {
        const ROUTE: &str = "/projects/{id}/ide-verify";

        assert!(
            !route_is_listed(READ_ONLY_ROUTES, &Method::POST, ROUTE)
                && !route_is_listed(RUN_CREATING_ROUTES, &Method::POST, ROUTE)
                && !route_is_listed(TEAM_ROUTES, &Method::POST, ROUTE)
                && !route_is_listed(EMAIL_ROUTES, &Method::POST, ROUTE)
                && !route_is_listed(COUNCIL_ROUTES, &Method::POST, ROUTE),
            "writing into a project's worktrees must stay out of every scope table"
        );

        for scope in [
            Scope::Run(7),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ] {
            assert!(
                !permits(&scope, &Method::POST, "/projects/7/ide-verify"),
                "{scope:?} must not be able to switch IDE verify"
            );
        }
    }

    // ---- The chat-browser door -------------------------------------------------------------

    /// The browser routes, mounted with stand-ins and layered with `require_token` exactly like
    /// `protected_router`. The session routes echo their body, so a 200 shows the body reached the
    /// handler intact after the door read it; `/browser/open` echoes the chat the door admitted.
    fn browser_door_router(state: AppState) -> Router {
        let echo = || post(|b: String| async move { b });
        Router::new()
            .route(
                "/browser/open",
                post(|c: Option<axum::Extension<ChatBrowser>>| async move {
                    c.map(|c| c.0.chat_id).unwrap_or_default()
                }),
            )
            .route("/browser/snapshot", echo())
            .route("/browser/act", echo())
            .route("/browser/look", echo())
            .route("/browser/screenshot", echo())
            .route("/browser/handoff", echo())
            .route("/browser/close", echo())
            .route("/browser/keep", post(|| async {}))
            .route("/browser/forget", post(|| async {}))
            .route("/browser/revoke", post(|| async {}))
            .route("/browser/readonly", post(|| async {}))
            .route("/browser/window", post(|| async {}))
            .route("/browser/return", post(|| async {}))
            .route("/browser/sessions", get(|| async {}))
            .route("/browser/sites/{project_id}", get(|| async {}))
            .route("/browser/writes/{project_id}", get(|| async {}))
            .route("/browser/sessions/{id}/live", get(|| async {}))
            .route("/browser/embedded/prepare", post(|| async {}))
            .route("/browser/embedded/register", post(|| async {}))
            .route(
                "/browser/embedded/tabs/{tab}/bind",
                post(|| async {}).delete(|| async {}),
            )
            .route("/browser/embedded/requests", get(|| async {}))
            .route("/browser/embedded/requests/{id}/ack", post(|| async {}))
            .route("/browser/embedded/sessions/{id}/closed", post(|| async {}))
            .route("/browser/embedded/sessions/{id}/owner", post(|| async {}))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_token,
            ))
            .with_state(state)
    }

    /// A browser session row as `seat.rs::row` writes one, with the owner columns chosen by the
    /// caller.
    async fn browser_session_row(
        state: &AppState,
        run_id: Option<i64>,
        owner_chat_id: Option<&str>,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO browser_sessions
                (sidecar_id, run_id, project_id, profile_kind, profile_id, requested_url,
                 final_url, rule, mode, owner_chat_id, opened_at)
             VALUES ('s1', ?, 'acme', 'project', 'acme', 'https://example.org/',
                     'https://example.org/', 'project-site', 'agent', ?, '2026-08-16T10:00:00Z')",
        )
        .bind(run_id)
        .bind(owner_chat_id)
        .execute(&state.pool)
        .await
        .expect("insert session")
        .last_insert_rowid()
    }

    async fn post_body_status(
        app: &Router,
        uri: &str,
        bearer: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri(uri)
                    .header("Authorization", format!("Bearer {bearer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    const CHAT_SESSION_ROUTES: [&str; 6] = [
        "/browser/snapshot",
        "/browser/act",
        "/browser/look",
        "/browser/screenshot",
        "/browser/handoff",
        "/browser/close",
    ];

    /// A chat key reaches the session routes only for a session its own chat owns: by the stamped
    /// `owner_chat_id`, or by the run that opened it. Another chat's session, a session that does
    /// not exist and a body that names no session are all refused — and the body the handler
    /// receives is the one the client sent.
    #[tokio::test]
    async fn chat_browser_door_admits_a_chat_turn_only_on_its_own_session() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-1").await.unwrap();
        let turn = running_turn_of(&state, "c-1").await;
        let by_run = browser_session_row(&state, Some(turn), None).await;
        let by_stamp = browser_session_row(&state, None, Some("c-1")).await;
        let others = browser_session_row(&state, None, Some("other")).await;
        let app = browser_door_router(state);

        for route in CHAT_SESSION_ROUTES {
            for session in [by_run, by_stamp] {
                let body = format!("{{\"session_id\":{session}}}");
                let (status, echoed) = post_body_status(&app, route, &key, &body).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{route} on its own session {session}"
                );
                assert_eq!(echoed, body, "{route}: the handler must still get the body");
            }
            let theirs = format!("{{\"session_id\":{others}}}");
            assert_eq!(
                post_body_status(&app, route, &key, &theirs).await.0,
                StatusCode::FORBIDDEN,
                "{route} on another chat's session"
            );
            assert_eq!(
                post_body_status(&app, route, &key, "{\"session_id\":987654}")
                    .await
                    .0,
                StatusCode::FORBIDDEN,
                "{route} on a session that does not exist"
            );
            assert_eq!(
                post_body_status(&app, route, &key, "{}").await.0,
                StatusCode::FORBIDDEN,
                "{route} with a body naming no session"
            );
            assert_eq!(
                post_body_status(&app, route, &key, "not json").await.0,
                StatusCode::FORBIDDEN,
                "{route} with a body that is not JSON"
            );
        }
    }

    /// The door is for a chat's key. A plain run key — a run with no chat — gets nothing on the
    /// browser routes, even for a session its own run opened.
    #[tokio::test]
    async fn chat_browser_door_refuses_a_run_key_with_no_chat() {
        let state = test_state("control-token").await;
        let (run, key) = running_run_with_token(&state).await;
        let session = browser_session_row(&state, Some(run), None).await;
        let app = browser_door_router(state);

        let body = format!("{{\"session_id\":{session}}}");
        for route in CHAT_SESSION_ROUTES {
            assert_eq!(
                post_body_status(&app, route, &key, &body).await.0,
                StatusCode::FORBIDDEN,
                "{route} must stay closed to a run with no chat"
            );
        }
        assert_eq!(
            post_body_status(&app, "/browser/open", &key, "{}").await.0,
            StatusCode::FORBIDDEN,
            "a run with no chat may not open a browser either"
        );
    }

    /// A chat key may open a browser — the handler is handed who is asking — and nothing else on
    /// the pillar: the human's controls and every listing stay Admin-only.
    #[tokio::test]
    async fn chat_browser_door_admits_open_and_keeps_admin_routes_closed() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-1").await.unwrap();
        let turn = running_turn_of(&state, "c-1").await;
        let session = browser_session_row(&state, Some(turn), None).await;
        let app = browser_door_router(state);

        let (status, chat) = post_body_status(&app, "/browser/open", &key, "{}").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(chat, "c-1", "the handler is told which chat opened it");

        let body = format!("{{\"session_id\":{session}}}");
        for route in [
            "/browser/keep",
            "/browser/forget",
            "/browser/revoke",
            "/browser/readonly",
            "/browser/window",
            "/browser/return",
        ] {
            assert_eq!(
                post_body_status(&app, route, &key, &body).await.0,
                StatusCode::FORBIDDEN,
                "{route} is the human's control and stays closed to a chat key"
            );
        }
        for route in [
            "/browser/embedded/prepare",
            "/browser/embedded/register",
            "/browser/embedded/requests/er-1/ack",
            "/browser/embedded/sessions/s1/closed",
            "/browser/embedded/sessions/s1/owner",
        ] {
            assert_eq!(
                post_body_status(&app, route, &key, "{}").await.0,
                StatusCode::FORBIDDEN,
                "{route} is the shell's and stays closed to a chat key"
            );
        }
        for uri in [
            "/browser/sessions".to_string(),
            "/browser/sites/acme".to_string(),
            "/browser/writes/acme".to_string(),
            "/browser/embedded/requests".to_string(),
            format!("/browser/sessions/{session}/live"),
        ] {
            assert_eq!(
                status_of(&app, "GET", &uri, &key).await,
                StatusCode::FORBIDDEN,
                "{uri} stays closed to a chat key"
            );
        }
    }

    // ---- The browser-agents door -----------------------------------------------------------

    /// The assistant routes a chat turn might reach for, mounted with stand-ins and layered with
    /// `require_token` exactly like `protected_router`. `POST /assistant/browser-agents` echoes its
    /// body, so a 200 shows the body reached the handler intact.
    fn browser_agents_door_router(state: AppState) -> Router {
        Router::new()
            .route(
                "/assistant/browser-agents",
                post(|b: String| async move { b }).get(|| async {}),
            )
            .route("/assistant/chats/{id}/relay", post(|| async {}))
            .route("/assistant/chats/{id}/link", post(|| async {}))
            .route("/assistant/message", post(|| async {}))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_token,
            ))
            .with_state(state)
    }

    const BROWSER_AGENT_BODY: &str = "{\"task\":\"find the opening hours\"}";

    /// A chat turn's key may start a linked browser agent, and that is the only assistant route
    /// the door opens: relaying, linking and messaging stay Control-only. The door is for a chat
    /// turn, so a chatless run's key, a read-only key and a run-creating key are all refused (the
    /// route is in neither fixed table).
    #[tokio::test]
    async fn a_chat_turns_run_key_may_post_browser_agents_and_no_other_assistant_route() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-mother").await.unwrap();
        running_turn_of(&state, "c-mother").await;
        let (_, chatless) = running_run_with_token(&state).await;
        let reader = stored_api_token(&state, "reader", ApiTokenLevel::ReadOnly).await;
        let launcher = stored_api_token(&state, "launcher", ApiTokenLevel::RunCreating).await;
        let app = browser_agents_door_router(state);

        let (status, echoed) =
            post_body_status(&app, "/assistant/browser-agents", &key, BROWSER_AGENT_BODY).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a chat turn may start a browser agent"
        );
        assert_eq!(
            echoed, BROWSER_AGENT_BODY,
            "the handler must still get the body"
        );

        for route in [
            "/assistant/chats/c-other/relay",
            "/assistant/chats/c-mother/relay",
            "/assistant/chats/c-other/link",
            "/assistant/message",
        ] {
            assert_eq!(
                post_body_status(&app, route, &key, "{}").await.0,
                StatusCode::FORBIDDEN,
                "{route} stays closed to a chat key"
            );
        }
        assert_eq!(
            status_of(&app, "GET", "/assistant/browser-agents", &key).await,
            StatusCode::FORBIDDEN,
            "the door is POST only; the listing stays Control-only"
        );

        for (who, bearer) in [
            ("a run with no chat", &chatless),
            ("a read-only key", &reader),
            ("a run-creating key", &launcher),
        ] {
            assert_eq!(
                post_body_status(
                    &app,
                    "/assistant/browser-agents",
                    bearer,
                    BROWSER_AGENT_BODY
                )
                .await
                .0,
                StatusCode::FORBIDDEN,
                "{who} may not start a browser agent"
            );
        }
        assert_eq!(
            post_body_status(
                &app,
                "/assistant/browser-agents",
                "control-token",
                BROWSER_AGENT_BODY
            )
            .await
            .0,
            StatusCode::OK,
            "the control token still reaches it"
        );
    }

    /// A device-authenticated request never uses the browser-agents door, whatever its level.
    #[tokio::test]
    async fn a_paired_device_is_refused_the_browser_agents_door() {
        let state = test_state("control-token").await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let mut sessions = Vec::new();
        for level in ALL_LEVELS {
            sessions.push(pair_device(&state, level, now).await.session);
        }
        let app = browser_agents_door_router(state);

        for session in &sessions {
            let (status, _) = send_with_session(
                &app,
                "POST",
                "/assistant/browser-agents",
                &key,
                Some(session),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }

    /// The door needs a chat turn that is running now. Once the turn ends its key authenticates
    /// nothing (the `resolve` rule), and a run whose `chat_id` is NULL or empty is refused even
    /// while it runs.
    #[tokio::test]
    async fn the_browser_agents_door_needs_a_running_chat_turn() {
        let state = test_state("control-token").await;
        let key = mint_chat_token(&state.pool, "c-mother").await.unwrap();
        let turn = running_turn_of(&state, "c-mother").await;
        let (_, null_chat) = running_run_with_token(&state).await;
        let empty_chat_run = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
             VALUES ('x', 'running', 'assistant', '', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let (empty_chat, secret) = mint_run_token(empty_chat_run);
        sqlx::query("UPDATE runs SET token = ? WHERE id = ?")
            .bind(&secret)
            .bind(empty_chat_run)
            .execute(&state.pool)
            .await
            .unwrap();
        let pool = state.pool.clone();
        let app = browser_agents_door_router(state);

        // While the turn runs its key is admitted, so the refusals below are about the turn.
        assert_eq!(
            post_body_status(&app, "/assistant/browser-agents", &key, BROWSER_AGENT_BODY)
                .await
                .0,
            StatusCode::OK
        );

        for (who, bearer) in [
            ("a run whose chat_id is NULL", &null_chat),
            ("a run whose chat_id is empty", &empty_chat),
        ] {
            assert_eq!(
                post_body_status(
                    &app,
                    "/assistant/browser-agents",
                    bearer,
                    BROWSER_AGENT_BODY
                )
                .await
                .0,
                StatusCode::FORBIDDEN,
                "{who} is not a chat turn"
            );
        }

        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(turn)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            post_body_status(&app, "/assistant/browser-agents", &key, BROWSER_AGENT_BODY)
                .await
                .0,
            StatusCode::UNAUTHORIZED,
            "a finished turn's key is dead"
        );
        // A `chat:` key can still resolve to a background task's launcher; that run is no longer
        // running, so the door refuses it whatever `resolve` returned.
        assert!(
            !chat_browser_agent_admits(&pool, &key, &Scope::Run(turn)).await,
            "a run that is not running is not a chat turn"
        );
    }

    // ---- messaging channel keys ----------------------------------------------------------

    /// The seven contract routes of a channel, as concrete (method, suffix) pairs under
    /// `/channels/<id>`.
    const CHANNEL_CONTRACT_CALLS: &[(&str, &str)] = &[
        ("PUT", "hello"),
        ("POST", "events"),
        ("POST", "media"),
        ("GET", "media/m_1"),
        ("GET", "outbox"),
        ("POST", "outbox/7/ack"),
        ("POST", "outbox/7/renew"),
    ];

    /// The owner's routes under or beside the same stem, as concrete (method, path) pairs.
    const CHANNEL_MANAGEMENT_CALLS: &[(&str, &str)] = &[
        ("GET", "/channels"),
        ("GET", "/channels/primary"),
        ("PUT", "/channels/primary"),
        ("POST", "/channels/telegram/pairing"),
        ("GET", "/channels/telegram/identities"),
        ("DELETE", "/channels/telegram/identities/4242"),
        ("PUT", "/channels/telegram/home"),
        ("GET", "/channels/telegram/topics"),
        ("POST", "/channels/telegram/topics/falhas/recreate"),
    ];

    /// Stand-ins for the contract routes, the management routes and a few control routes, behind
    /// the real middleware.
    fn channel_router(state: AppState) -> Router {
        use axum::routing::{delete, put};
        Router::new()
            .route("/channels/{channel}/hello", put(|| async {}))
            .route("/channels/{channel}/events", post(|| async {}))
            .route("/channels/{channel}/media", post(|| async {}))
            .route("/channels/{channel}/media/{media_id}", get(|| async {}))
            .route("/channels/{channel}/outbox", get(|| async {}))
            .route("/channels/{channel}/outbox/{id}/ack", post(|| async {}))
            .route("/channels/{channel}/outbox/{id}/renew", post(|| async {}))
            .route("/channels", get(|| async {}))
            .route("/channels/primary", get(|| async {}).put(|| async {}))
            .route("/channels/{channel}/pairing", post(|| async {}))
            .route("/channels/{channel}/identities", get(|| async {}))
            .route("/channels/{channel}/identities/{id}", delete(|| async {}))
            .route("/channels/{channel}/home", put(|| async {}))
            .route("/channels/{channel}/topics", get(|| async {}))
            .route(
                "/channels/{channel}/topics/{category}/recreate",
                post(|| async {}),
            )
            .route("/runs", get(|| async {}).post(|| async {}))
            .route("/proposals/{id}/approve", post(|| async {}))
            .route("/autopilot/kill", get(|| async {}).post(|| async {}))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_token,
            ))
            .with_state(state)
    }

    async fn channel_response(
        app: &Router,
        method: &str,
        uri: &str,
        bearer: &str,
    ) -> (StatusCode, Vec<u8>) {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header("Authorization", format!("Bearer {bearer}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    #[tokio::test]
    async fn channel_key_opens_the_seven_contract_routes_of_its_own_channel() {
        let state = test_state("control").await;
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let app = channel_router(state);
        for (method, suffix) in CHANNEL_CONTRACT_CALLS {
            let uri = format!("/channels/telegram/{suffix}");
            let (status, _) = channel_response(&app, method, &uri, &key).await;
            assert_eq!(status, StatusCode::OK, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn channel_key_on_another_channels_routes_gets_the_channel_mismatch_body() {
        let state = test_state("control").await;
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let app = channel_router(state);
        for (method, suffix) in CHANNEL_CONTRACT_CALLS {
            let uri = format!("/channels/fake/{suffix}");
            let (status, body) = channel_response(&app, method, &uri, &key).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json,
                serde_json::json!({ "error": "channel_mismatch" }),
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn channel_key_for_fake_is_isolated_from_telegram_too() {
        let state = test_state("control").await;
        let fake_key = mint_service_token(&state.pool, Service::Channel("fake"))
            .await
            .unwrap();
        let app = channel_router(state);
        let (own, _) = channel_response(&app, "POST", "/channels/fake/events", &fake_key).await;
        assert_eq!(own, StatusCode::OK);
        let (other, _) =
            channel_response(&app, "POST", "/channels/telegram/events", &fake_key).await;
        assert_eq!(other, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn channel_key_is_refused_on_lookalike_channel_ids() {
        let state = test_state("control").await;
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let app = channel_router(state);
        for id in ["Telegram", "telegram%2e", "telegram2", "%74elegram"] {
            let uri = format!("/channels/{id}/events");
            let (status, _) = channel_response(&app, "POST", &uri, &key).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        }
    }

    #[tokio::test]
    async fn channel_key_gets_a_bare_403_on_every_management_route_and_control_gets_200() {
        let state = test_state("control").await;
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let app = channel_router(state);
        for (method, uri) in CHANNEL_MANAGEMENT_CALLS {
            let (status, body) = channel_response(&app, method, uri, &key).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert!(body.is_empty(), "{method} {uri} must be a bare 403");
            let (status, _) = channel_response(&app, method, uri, "control").await;
            assert_eq!(status, StatusCode::OK, "control {method} {uri}");
        }
    }

    #[tokio::test]
    async fn channel_key_is_refused_on_control_routes() {
        let state = test_state("control").await;
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let app = channel_router(state);
        for (method, uri) in [
            ("GET", "/runs"),
            ("POST", "/runs"),
            ("POST", "/proposals/1/approve"),
            ("POST", "/autopilot/kill"),
        ] {
            assert_eq!(
                status_of(&app, method, uri, &key).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn channel_scope_is_not_reachable_with_the_email_or_council_keys() {
        let state = test_state("control").await;
        let email = mint_service_token(&state.pool, Service::Email)
            .await
            .unwrap();
        let council = mint_service_token(&state.pool, Service::Council)
            .await
            .unwrap();
        let app = channel_router(state);
        for key in [email, council] {
            assert_eq!(
                status_of(&app, "POST", "/channels/telegram/events", &key).await,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[tokio::test]
    async fn channel_scope_resolves_to_service_channel() {
        let state = test_state("control").await;
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        assert!(key.starts_with("telegram."));
        assert!(matches!(
            resolve(&state, &key).await,
            Some(Scope::Service(Service::Channel("telegram")))
        ));
        let (_, secret) = key.split_once('.').unwrap();
        assert!(resolve(&state, &format!("fake.{secret}")).await.is_none());
        assert!(resolve(&state, "unknown-channel.x").await.is_none());
    }

    #[tokio::test]
    async fn channel_scope_minting_again_replaces_the_previous_key() {
        let state = test_state("control").await;
        let first = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let second = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        assert!(resolve(&state, &first).await.is_none());
        assert!(resolve(&state, &second).await.is_some());
    }

    #[tokio::test]
    async fn channel_scope_touches_presence_on_admitted_requests_only() {
        let state = test_state("control").await;
        let epoch = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap();
        let hello = crate::channels::contract::Hello {
            kind: "telegram".to_owned(),
            version: crate::channels::contract::CONTRACT_VERSION.to_owned(),
            capabilities: crate::channels::contract::Capabilities::default(),
        };
        crate::channels::registry::record_hello(&state, "telegram", &hello, epoch)
            .await
            .unwrap();
        let key = mint_service_token(&state.pool, Service::Channel("telegram"))
            .await
            .unwrap();
        let presence_state = state.clone();
        let app = channel_router(state);

        // Refused (another channel's path, then a management route): presence stays untouched.
        assert_eq!(
            status_of(&app, "POST", "/channels/fake/events", &key).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(&app, "POST", "/channels/telegram/pairing", &key).await,
            StatusCode::FORBIDDEN
        );
        let seen = presence_state.channels.presence.seen("telegram").unwrap();
        assert_eq!(seen.last_poll_at, Some(epoch));

        // Admitted, on a route that is not the long-poll: presence moves.
        assert_eq!(
            status_of(&app, "POST", "/channels/telegram/events", &key).await,
            StatusCode::OK
        );
        let seen = presence_state.channels.presence.seen("telegram").unwrap();
        assert!(seen.last_poll_at.is_some_and(|at| at > epoch));
    }

    #[test]
    fn channel_scope_table_lists_only_the_contract_routes() {
        let scope = Scope::Service(Service::Channel("telegram"));
        for (method, suffix) in CHANNEL_CONTRACT_CALLS {
            let method: Method = method.parse().unwrap();
            assert!(permits(
                &scope,
                &method,
                &format!("/channels/telegram/{suffix}")
            ));
        }
        for (method, path) in CHANNEL_MANAGEMENT_CALLS {
            let method: Method = method.parse().unwrap();
            assert!(!permits(&scope, &method, path), "{method} {path}");
        }
        assert!(channel_path_admits(&scope, "/channels/telegram/events"));
        assert!(!channel_path_admits(&scope, "/channels/fake/events"));
        assert!(!channel_path_admits(&scope, "/runs"));
        assert!(channel_path_admits(
            &Scope::Control,
            "/channels/fake/events"
        ));
    }

    #[test]
    fn channel_scope_manifest_ids_never_collide_with_other_key_prefixes() {
        for manifest in crate::channels::registry::all() {
            assert!(!matches!(
                manifest.id,
                "email" | "council" | "api" | "team" | "chat"
            ));
            assert!(
                manifest.id.parse::<i64>().is_err(),
                "{} would read as a run id",
                manifest.id
            );
            assert!(!manifest.id.contains([':', '.']));
        }
    }

    use crate::sandbox::assistant_routes::ASSISTANT_ROUTES;

    /// Every route the owner alone may use: approving, landing, the brake and configuration.
    const OWNER_ONLY: &[(Method, &str)] = &[
        (Method::POST, "/proposals/{id}/approve"),
        (Method::POST, "/proposals/{id}/reject"),
        (Method::POST, "/autopilot/kill"),
        (Method::POST, "/vcs/requests/{id}/approve"),
        (Method::POST, "/vcs/requests/{id}/refuse"),
        (Method::POST, "/land"),
        (Method::GET, "/config/secrets"),
        (Method::PUT, "/config/secrets/{name}"),
        (Method::POST, "/config/machine"),
        (Method::POST, "/config/capture"),
        (Method::PUT, "/settings/{scope}/{name}"),
    ];

    #[tokio::test]
    async fn the_assistant_scope_reaches_only_its_listed_routes() {
        let state = test_state("control-token").await;
        let key = crate::sandbox::assistant_routes::mint_assistant_token(&state.pool, "chat-a")
            .await
            .expect("mint the assistant key");
        assert_eq!(resolve(&state, &key).await, Some(Scope::Assistant));
        // The same secret under the `chat:` family is another scope, and a wrong secret nothing.
        assert_eq!(
            resolve(&state, "assistant:chat-a.nope").await,
            None,
            "a wrong secret authenticates nothing"
        );
        assert_eq!(
            resolve(&state, "assistant:other-chat.nope").await,
            None,
            "an unknown conversation authenticates nothing"
        );

        for (method, route) in ASSISTANT_ROUTES {
            assert!(
                permits_route(&Scope::Assistant, method, route),
                "{method} {route} is listed and must be reachable"
            );
        }
        for (method, route) in [
            (Method::POST, "/hooks/pretooluse-decision"),
            (Method::GET, "/status"),
            (Method::DELETE, "/runs/{id}"),
            (Method::GET, "/config/secrets"),
        ] {
            assert!(
                !permits_route(&Scope::Assistant, &method, route),
                "{method} {route} is not listed and must be refused"
            );
        }
    }

    #[tokio::test]
    async fn no_sandbox_scope_reaches_land_approve_killswitch_or_config_routes() {
        let sandboxed = [
            Scope::Assistant,
            Scope::TeamRun("team-1".to_owned()),
            Scope::Run(1),
            Scope::Service(Service::Council),
            Scope::Service(Service::Email),
        ];
        for scope in &sandboxed {
            for (method, route) in OWNER_ONLY {
                assert!(
                    !permits_route(scope, method, route) && !permits(scope, method, route),
                    "{scope:?} reaches {method} {route}"
                );
            }
        }
        // Walking the table itself: nothing in it names an owner-only stem.
        for (method, route) in ASSISTANT_ROUTES {
            for stem in [
                "approve",
                "reject",
                "land",
                "/config",
                "/settings",
                "secrets",
            ] {
                assert!(
                    !route.contains(stem),
                    "ASSISTANT_ROUTES lists {method} {route}, which matches the owner-only stem {stem}"
                );
            }
            assert!(
                !(method == Method::POST && route.contains("kill")),
                "the kill switch is not the assistant's to set"
            );
        }
    }
}
