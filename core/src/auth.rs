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

/// 32 random alphanumerics, with no marker. The raw material of every credential below; nothing
/// the daemon hands out should be this bare string any more — see [`mint_secret`].
fn generate_token() -> String {
    rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

/// The marker every secret this daemon mints opens with, the way GitHub's open with `ghp_`.
///
/// It exists for `redact.rs`. Before it, a run key was `<run_id>.<32 alnum>` and a sidecar key
/// `<service>.<32 alnum>` — nothing in either that a scanner could tell from `file.rs` with a long
/// tail, so the redactor could only catch the families that happened to carry `api:`/`team:`/
/// `chat:`. With it, every key is recognisable on its own, wherever it lands in a log.
pub const SECRET_PREFIX: &str = "nos_";

/// A fresh secret of one family: `nos_<kind>_<32 alnum>`.
///
/// The marker goes in the SECRET half, never in front of the whole key, so the `<id>.` /
/// `api:<name>.` / `team:<id>.` / `chat:<id>.` structure `resolve` splits on is untouched. And
/// because what is stored is exactly this string, verification needs no change of its own: a new
/// key's secret compares against a new stored value, and a key minted before the prefix existed
/// still compares against the bare value stored beside it. Nothing is rewritten, so nothing that
/// already works stops working; the bare keys retire as their runs end and their rows are
/// re-minted.
///
/// `kind` is a short lowercase tag naming the family (`ctl`, `run`, `api`, ...), 2 to 8 letters,
/// which is the shape `redact::nucleos_secrets` looks for. It is never parsed back: it is there so
/// a person reading a redaction knows what leaked, nothing more.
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
/// The daemon had exactly one key, and `runs::run_env` handed it to every spawned CLI. `worktree`
/// and `shadow` runs launch with `ToolPolicy::Unrestricted`, so they own a Bash tool, and the
/// classifier calls `echo $NUCLEOS_DAEMON_TOKEN` a `read-local` action — allowed even in shadow
/// mode, whose entire premise is watching a run work without letting it act. That run could print
/// the key that approves its own proposals and disengages the kill switch, and every decision the
/// hook made after that was advisory. A gate is only a gate while what is behind it cannot be
/// reached another way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The human's key: the shell reads it from Credential Manager, the telegram sidecar is
    /// launched with it because it is that shell reached from a phone, and orchestrator turns carry
    /// it because they act for the user. Every route.
    ///
    /// An orchestrator turn is the one agent that holds this, and it can because
    /// `ToolPolicy::McpOnly` leaves it no Bash, no Read and no Write — it has no way to look at its
    /// own environment. That is the property that makes it safe, not the mode's name.
    Control,
    /// One autonomous run's key. Minted when the run is created, dead the moment the run stops
    /// running, and good for exactly seven routes: three are one conversation about its own tool
    /// calls — asking the safety gate beforehand, waiting for a person's answer when the gate
    /// cannot decide alone, and reporting back what actually happened — the fourth leaves one
    /// evidenced finding for the next node of its own job, the next two ask the daemon to verify a
    /// worktree and read the ticket back, and the last files one workflow ledger record against
    /// that same worktree.
    ///
    /// Nothing is lost by keeping it that narrow — an `--mcp-config` goes only to orchestrator
    /// turns, job and tree-node runs (their own box) and plain `worktree` runs (a restricted box:
    /// `record`, `verify`, `verify_status`), so a `shadow`, `real`, triage or non-worktree run has
    /// no daemon tool to call in the first place. Everything such a run wants to do goes through
    /// the gate, which is the point.
    Run(i64),
    /// A sidecar's key, good for the routes that sidecar's pillar owns and nothing else.
    Service(Service),
    /// One team run's key, good for `TEAM_ROUTES` and dead once the run stops being live.
    ///
    /// It looks like `Run` and behaves like `Service`, and the reason is the one difference between
    /// a department and a council. `Service` would have been the exact sibling — the enum
    /// enumerates "a subprocess of ours that must not hold the controls", and a team run qualifies
    /// — except that `mint_service_token` stores one row per NAME, minted at startup and shared by
    /// every seat, because a seat needs no identity of its own. A team run does: `read_team_file`
    /// has to resolve WHICH folder, and a token shared by every run names none of them.
    ///
    /// `String` and not `i64` because `team_runs.id` is TEXT.
    TeamRun(String),
    /// An orchestrator turn's key (`assistant:<chat>.<secret>`), good for `ASSISTANT_ROUTES` only.
    ///
    /// It replaces the daemon's control token in an orchestrator turn's environment (sandbox spec
    /// D5), so a turn that is compromised cannot approve a proposal, land, or touch the kill switch.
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

/// The second door of the same conversation, and the only other one a run had until this route
/// grew a third.
///
/// The gate above answers in milliseconds because the hook can only wait five seconds. A tool call
/// somebody has to say yes to cannot be answered in five seconds, so the gate says `asking` and the
/// hook comes back here to wait — which is a call that BLOCKS, and therefore had to be its own
/// route rather than a slower version of the first.
///
/// A run reaches only its own question: `hooks::wait_for_run` finds the ask by the run id the key
/// names, and a run has at most one tool call in flight because the hook that asks is synchronous.
const ASK_WAIT_ROUTE: &str = "/hooks/ask-wait";

/// The third door: the OUTCOME of the same tool call the first two routes decided about and waited
/// on, reported after the fact.
///
/// It is not a narrower version of `HOOK_ROUTE` — the handler behind it never returns a `Decision`
/// and can never block anything, because by the time it fires the tool has already run (or already
/// failed). It sits in the same `Scope::Run` arm as the other two rather than in a table of its
/// own for the same reason they do: this is still one run asking about one tool call of its own,
/// now completing the loop instead of opening it.
const POSTTOOLUSE_ROUTE: &str = "/hooks/posttooluse";

/// The engine-neutral twin of `HOOK_ROUTE`: an engine adapter asks the node gate about one tool
/// call of its own run. Granted to a run key for exactly the reason `HOOK_ROUTE` is.
const NODE_GATE_ROUTE: &str = "/hooks/node-gate";

/// The engine-neutral twin of `POSTTOOLUSE_ROUTE`: the outcome of that same call, which also taints
/// the run when the call read third-party text. Never a decision.
const NODE_GATE_POST_ROUTE: &str = "/hooks/node-gate-post";

/// The fourth door of the same tool call: it waits for machine capacity AFTER the gate allowed the
/// call. It never decides anything, and the hook side fails open — a daemon that does not answer
/// lets the command run.
const ADMIT_ROUTE: &str = "/hooks/admit";

/// The only knowledge route a run's key reaches; it writes a working-layer row in the caller's own
/// job and nothing else.
const FINDING_ROUTE: &str = "/knowledge/findings";

/// Ask the daemon to run verification (checks or tests) over a worktree, and read a ticket back.
/// A run reaches them because only the daemon runs verification; both are POST so the literal-path
/// rule of `Scope::Run` covers them. The daemon, not this table, confines a run to its own worktree.
const VERIFY_ROUTE: &str = "/verify";
const VERIFY_STATUS_ROUTE: &str = "/verify/status";

/// File one workflow ledger record (the `record` tool). A run reaches it for the reason it reaches
/// `/verify`: the record is filed against the run's own worktree, which the daemon resolves and
/// fences exactly as it does for verification — this table only lets the request in.
const WORKFLOW_RECORD_ROUTE: &str = "/workflow/records";

/// Append to the project's memory or decisions, or list them (`memory_append`, `decision_append`,
/// `context_list`). Reached by a run for the reason it reaches `/workflow/records`: the daemon
/// resolves the project from the run's own worktree.
const CONTEXT_ROUTE: &str = crate::central::context::api::CONTEXT_ROUTE;

/// The task-claim routes (`task_list`, `task_claim`, `task_release`, `task_done`, `task_report`,
/// `task_decline`). A run reaches them for the reason it reaches `/verify`: the holder is the run
/// itself, taken from this key's
/// scope by the handler, never from the body; this table only lets the request in. All POST, so
/// the literal-path rule of `Scope::Run` covers them.
const TASK_ROUTES: [&str; 6] = [
    "/tasks/list",
    "/tasks/claim",
    "/tasks/release",
    "/tasks/done",
    "/tasks/report",
    "/tasks/decline",
];

/// The email sidecar's whole daemon surface: report what it fetched, and ask where it got to.
///
/// Two routes, and that is not a simplification — `daemon/client.go` builds a URL in exactly two
/// places, so this list is complete by construction rather than by inspection. The process on the
/// other end parses MIME written by strangers, which is the best reason in the system to keep the
/// blast radius of a parsing bug down to "it can tell the daemon about mail".
const EMAIL_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/email/cursor"),
    (Method::POST, "/email/incoming"),
];

/// The contract routes of a messaging channel's own key (D.15.1): the seven an adapter calls, and
/// nothing else. Never a prefix: `/channels/{channel}/pairing`, `/identities` and `/home` live under
/// the same `/channels/{channel}/` stem and are the owner's, so a `/channels/{channel}/*` grant would
/// let an adapter pair itself. `{channel}` matches any segment here; `channel_path_admits` then
/// requires it to be the key's own channel id.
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
/// This is deliberately not "every GET": adding a route must not silently disclose it to every
/// read-only key. Kill-switch and budget readouts stay administrative because the packet treats
/// those control surfaces as a family, and token listing stays administrative because it reveals
/// durable credential metadata.
///
/// `GET /files/download` is here and the four routes that CHANGE that folder — `POST /files/folder`,
/// `/files/upload`, `/files/move` and `DELETE /files` — are in no table at all, which leaves them to
/// Admin and the control token. Reading a filed file discloses what `GET /email/{id}/attachments/…`
/// already does, so refusing it would protect nothing; rearranging or deleting somebody's folder is
/// a different act, and the folder holds the only copy of an attachment once the mail it came from
/// has expired.
///
/// The trash follows the routes that change the folder, not the ones that read it: `POST
/// /files/restore` is a write into the root, and `GET /files/trash` — though it changes nothing —
/// is the doorway to that write and a list of what the owner chose to be rid of. Both are in no
/// table either.
const READ_ONLY_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/status"),
    (Method::GET, "/routes/search"),
    (Method::GET, "/health/readout"),
    (Method::GET, "/backups"),
    (Method::GET, "/autopilot/state"),
    (Method::GET, "/projects"),
    // How much work fits and what is in flight. A state that changes nothing, and `/projects`'
    // companion — but written in by hand, because this table is not "every GET" and the comment
    // above says why.
    (Method::GET, "/concurrency"),
    // Watching a run work is watching. It returns the same bytes `GET /runs/{id}` already hands a
    // read-only key in `stdout`, only sooner — so withholding it would protect nothing and would
    // make the live view the one thing a reader had to be an admin to see.
    (Method::GET, "/runs/{id}/tail"),
    // The rules in force, beside `/concurrency` for the same reason it is here: it describes the
    // shape of the fleet and changes nothing. Asking for one is Admin's; reading which exist is not.
    (Method::GET, "/fleet/exclusions"),
    (Method::GET, "/fleet/exclusions/requests"),
    (Method::GET, "/projects/{id}/ls"),
    (Method::GET, "/projects/{id}/cat"),
    (Method::GET, "/projects/{id}/grep"),
    (Method::GET, "/projects/{id}/diff"),
    // The rest of the same family, added when the workspace gave them callers. Each is strictly
    // less than one already here: `blame` is metadata about lines `cat` returns whole, `log` and
    // `branches` are the history behind the `diff`, and `changed` is a file list plus a count. A
    // reader that may read the files and may not learn who last touched a line is a distinction
    // with nothing behind it.
    //
    // `readings` is thirty days of this project's own tallies — cost, gate, tokens, time to land —
    // and belongs beside `/projects` for the reason `/concurrency` does: it describes the shape of
    // the work and changes none of it.
    //
    // `worktree` hands back an absolute path on this machine. Listed anyway, and the argument is
    // the same one `/runs/{id}/tail` is listed under: the holder can already read every file in
    // that checkout through `cat?run=`, so withholding where it sits protects nothing and would
    // make the door to an editor the one thing a reader had to be an admin to open.
    //
    // `ownership` is the write boundary, read. Knowing which files the app would write is not
    // permission to write one — `PUT /settings/{scope}/{name}` is in no table at all — and a fence
    // only a privileged caller can see is a fence nobody can argue with.
    //
    // `map` lists every source path in the project and the import graph between them — and, since
    // the junction moved onto this route, the text of every approved decision read against that
    // graph. A reader who already reaches `cat`, `grep` and `blame` can already read the contents
    // of those same files, so a list of their names grants nothing it did not already have; and
    // the decisions are the grant `map/decisions` is justified under in the next paragraph, on an
    // argument that does not weaken by their being approved — either way they are sentences lifted
    // out of a spec sitting in a folder this reader can `cat` whole. So the permission does not
    // change and no row is added: `map` was already in this table. The sentence is corrected
    // rather than left standing, because a comment that still read "and nothing else" is how the
    // next reader concludes the decisions arrived on this route without anybody weighing them.
    //
    // `map/decisions` is the pile nobody has read yet: sentences a model lifted out of a document
    // already sitting in that project's folder. A reader who reaches `map` and `cat` can read the
    // spec they came from whole, so the extract of it grants nothing they did not already have.
    // Only the GET. `POST /projects/{id}/map/extract`, `POST /projects/{id}/map/decisions/{n}`,
    // `POST /projects/{id}/map/stamps` and `POST /projects/{id}/map/triage` are in NO table, here
    // or in `RUN_CREATING_ROUTES`, which leaves them to Admin and the control token by
    // default-deny — and all four belong there. Extracting spends a model, which a read-only key
    // never bought; approving is what puts a line in the map. Neither is a read, and neither is a
    // thing done on the owner's behalf by a weaker key.
    //
    // The fourth is the extraction's argument doubled and is listed rather than left implied,
    // because an enumeration that stopped at three is how the next reader concludes the triage
    // route was weighed and allowed: it spends a model PER DECISION, so a read-only key that could
    // reach it could spend a whole backlog's worth of somebody else's money in one request. It
    // takes no id at all, which makes the exposure the entire project rather than one line.
    //
    // The third has the sharpest claim of the four, and it is worth writing down because the
    // absence of a row is the entire enforcement and an absence explains nothing to whoever reads
    // this next. A stamp is the owner's VERDICT — *está como quero* — and §6 of the map spec takes
    // that one act away from the model on purpose: the model may compress a spec and may say a node
    // deserves a look, and may never put anything green. §6.1 gives the reason in one sentence:
    // returning that authority "pela porta da renderização" turns the map back into false confidence,
    // now carrying the authority of a traffic light. A read-only key writing one would be that same
    // door with a different handle — an automated caller minting the owner's answer, on the one
    // question this whole feature exists because only they can answer. Every other write here is a
    // thing the owner could have done themselves in a moment; this one is the moment.
    //
    // `map/specs` is the list of filenames a reader can already see through `ls` — it names
    // nothing `cat` could not already show. Naming them here is what lets the extraction button
    // offer a choice instead of a text box; it spends no model and settles nothing, so it costs
    // this key no more than `map` beside it does.
    //
    // `map/silenced` is the same grant a third time and needs no new argument: §6.2's pile is the
    // decisions a model saw nothing worth the owner's time in, each one a sentence lifted out of a
    // spec sitting in that project's folder — which a reader holding `map`, `map/decisions` and
    // `cat` can already read whole — plus the reason the triager gave and the name of the brain
    // that gave it. Neither of those two is a fact about anything outside this project.
    //
    // `map/orphan` says which file carried a `§` and in which commit it stopped, for one section
    // of one document. Every fact in that answer — a path, a commit id, a committer date, a commit
    // subject — is one `log` and `blame` beside it already hand over, out of the same repository,
    // and the section it is asked about is a heading from a spec `map/decisions` already grants.
    // It reads history where the routes above read the present, and that is a different git call
    // rather than a different grant.
    //
    // Listed rather than left implied, because §6.2 requires the pile to be *"sempre acessível"*
    // and a route that answered `403` to a key holding `map` would be a filter on that
    // accessibility wearing the shape of a permission. The `POST …/map/triage` beside it stays in
    // NO table for the reason given four paragraphs up, and the pair is worth reading together:
    // this is the pile a run left behind, and that one is what spends a model per decision to
    // fill it.
    (Method::GET, "/projects/{id}/readings"),
    // Trends over the same rows `/projects/{id}/readings` totals, and the quota history behind
    // `/quota`: aggregates of what this key already reads (run ids and costs come out of `/runs`
    // too), no secrets, nothing changed.
    (Method::GET, "/projects/{id}/analytics"),
    (Method::GET, "/analytics"),
    (Method::GET, "/analytics/quota"),
    // Pipeline and autopilot health: counts, ids, group names and shas over tables this key
    // already reads elsewhere; no free text and no command output (spec analytics-pipeline §9).
    (Method::GET, "/projects/{id}/analytics/pipeline"),
    (Method::GET, "/analytics/pipeline"),
    // The owner's own development time (spec analytics-devtime §8): aggregates of the devtime spans,
    // turns and messages, and the findings list with each rule's precision — ids, counts and closed
    // vocabularies only, never prompt text, commands or file paths, nothing changed. Marking a finding
    // (`POST /analytics/devtime/findings/{key}/mark`) writes `devtime_feedback` and is in NO table;
    // nor is `POST /analytics/devtime/prices/refresh`, which rewrites `nucleos-models.yaml`.
    // One deliberate exception to "nothing changed": a devtime view that meets a model without a
    // price may start a background price refresh (`price_refresh::note_unpriced`) — two GETs of
    // fixed public vendor pages and a rewrite of the price block of `nucleos-models.yaml`. A
    // read-only key can cause that but not steer it: nothing from the request reaches the fetch or
    // the file, the rest of the file is kept byte for byte, it runs at most once per
    // `AUTO_RETRY_HOURS`, and `auto_refresh_prices: false` turns it off. Accepted rather than
    // gated, because an estimated cost on stale prices is the worse outcome.
    (Method::GET, "/analytics/devtime"),
    (Method::GET, "/analytics/devtime/findings"),
    // The automatic actions' reads: the promotion report per pair and the shadow decisions list,
    // closed fields only (template id, params, ids, counts; no session, subject or text). The
    // verdict mark and the promotion write `devtime_shadow` / `devtime_action_state` and are in NO
    // table, like the findings mark.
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
    // The transitions are text of source files `cat` and `grep` already return whole, plus a path
    // and a line, and `root` is the path `worktree` already hands this key.
    (Method::GET, "/projects/{id}/map/states"),
    (Method::GET, "/projects/{id}/map/silenced"),
    (Method::GET, "/projects/{id}/map/orphan"),
    // Names, paths and line numbers of files this key can already `cat`, plus the root
    // `worktree` already hands it.
    (Method::GET, "/projects/{id}/map/flows"),
    (Method::GET, "/feed"),
    // The same lines `/feed?scope=all` already hands this key, read as a window instead of the newest
    // fifty — so refusing it would protect nothing. Where the owner stopped reading is a number
    // about those lines. Moving it is `POST /feed/seen`, in no table: what the owner has seen is
    // theirs to say, and a key that could mark everything read could hide what the page surfaces.
    (Method::GET, "/feed/timeline"),
    (Method::GET, "/feed/seen"),
    (Method::GET, "/runs"),
    (Method::GET, "/presets"),
    (Method::GET, "/presets/{id}"),
    (Method::GET, "/runs/awaiting-approval"),
    (Method::GET, "/runs/{id}"),
    // The router-advice report is an aggregate over rows `GET /runs` already lists, so it
    // discloses nothing a read-only key cannot reach already.
    (Method::GET, "/route/report"),
    // A stop report reads rows that already happened: the run's own row plus, for a `gate` or
    // `timeout` kind, the `shadow_decisions` leading up to it. It starts nothing and holds no
    // resource, so a read-only key that could not reach it would have to be handed Admin — the
    // scope that CAN launch runs — for a route that launches none. The narrower grant is the
    // safer one.
    (Method::GET, "/runs/{id}/stop"),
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
    // Reading the archive of pages this machine has already fetched is a read of local state, like
    // the mail queue beside it. It reaches no network.
    (Method::GET, "/web/pages"),
    (Method::GET, "/web/pages/{id}"),
    // Reading one queued git operation's state. A ticket says what was asked for and how it ended;
    // it starts nothing, runs nothing and holds no repository.
    //
    // `GET /vcs/requests/{id}/wait` is deliberately NOT here, though it reads the same row and
    // returns the same shape. The argument is least privilege and nothing else: anyone who may read
    // a ticket can poll the route above and learn everything waiting would tell them, so granting
    // the wait buys the holder no capability it lacks — and an unneeded grant is one more thing to
    // be wrong about later.
    //
    // Deliberately NOT argued as load: a key that can poll `{id}` in a tight loop generates more
    // work than one blocked in a 45-second wait, so "it ties the daemon up" would be an argument a
    // disagreeing reader wins. What the exclusion removes is convenience, not capability, and that
    // is exactly why it costs nothing to keep.
    (Method::GET, "/vcs/requests"),
    (Method::GET, "/vcs/requests/{id}"),
    // Searching is listed here because the alternative is worse, not because it is free: it does
    // send a query off this machine. But it starts no run, holds no tools, and returns titles and
    // URLs — and a read-only key that cannot search would push every caller to Admin, which is the
    // scope that CAN start runs. The narrower grant is the safer one.
    (Method::POST, "/web/search"),
];

/// The current HTTP entry points that create a new run.
///
/// `POST /runs/{id}/message` is deliberately absent and must not be added. Creating a run authorises
/// the prompt supplied at that moment, in advance of the run existing; steering injects text into a
/// live session that already holds tools, past every check its creation went through — a prompt
/// nobody reviewed reaching a process nothing is about to review again. That is precisely what the
/// email pillar's design forbids for content nobody vouches for, so speaking into a run stays its own
/// authorization rather than a consequence of being allowed to start one.
///
/// `POST /jobs/{id}/notes` is deliberately absent for the `POST /runs/{id}/message` reason exactly,
/// and it is the entry most likely to be added here by mistake: `POST /jobs` is on the list below,
/// and a note lives at a URL one segment from it, so filing the two together reads as consistency.
/// It is not. Creating a job authorises the prompt supplied at that moment, before the work exists;
/// a note adds a second author to work already running past every check its creation went through,
/// and the wait between leaving it and its being read is the only difference from steering. Leaving
/// one is Admin's.
///
/// `POST /email/send` is deliberately absent from this table and from `READ_ONLY_ROUTES` both, for
/// the same shape of reason. A run-creating key buys the prompt it supplies at the moment it
/// supplies it; a message leaving this machine under the mailbox owner's own address is not
/// something that key ever bought, and it is the one act in the pillar its owner cannot undo.
/// `EMAIL_ROUTES` is the sharpest case: the sidecar is the process that parses MIME written by
/// strangers, so it must not hold the key to the route that replies to them. Sending is Admin's.
///
/// `POST /web/read` is deliberately absent from both tables, so it needs Admin. `POST /web/search`
/// is not, and the asymmetry is the point: a search returns titles and URLs, while a read pulls a
/// stranger's prose into this machine's store and index, where later callers will meet it. A
/// read-only key naming any URL it likes is a way to plant text for somebody else to read.
///
/// `POST /vcs/requests` is absent from both tables for the `POST /email/send` reason, not the
/// `POST /runs` one, and the distinction is the whole of it. A run-creating key buys a run: work in
/// a disposable worktree that a human reviews before anything of it survives. A queued merge is the
/// opposite end — it is the act that makes work survive, published to a branch other people build
/// on, and like a sent message it is the one thing in its pillar its owner cannot undo. That it is
/// spelled `POST` and mentions a repository makes it look like a sibling of `/runs`; it is a sibling
/// of `/email/send`. Queueing is Admin's.
///
/// `POST /github/requests` inherits that question and its answer without alteration, and it is the
/// clearer instance of the two: a queued merge at least leaves the machine only at the end, and this
/// route IS the leaving. It is absent from both tables, so a read-only key cannot reach it and a run
/// that tried to speak to the API directly cannot either.
///
/// **That absence is what makes ONE route safe for two tools.** The reading half and the acting half
/// share this door, and the partition between them is held by the parameter TYPES at the tool
/// boundary rather than by the transport. A transport-level partition would be worth having if this
/// were reachable by the agent the tools serve; it is not, because of the line above.
///
/// `POST /assistant/message` is deliberately absent, though it reads like a sibling of `/runs`: it
/// does not buy a run, it buys a turn of the ORCHESTRATOR. An `McpOnly` turn is spawned holding the
/// daemon's control token (`assistant::chat_key::turn_env`) and therefore the tools that approve
/// proposals, queue merges and send mail; and the body names its own `origin`, so `"shell"` buys a
/// rooted turn with Bash and Write in the project. A run-creating key that could post here would hold
/// Control by one hop. Every legitimate caller — the shell and the Telegram sidecar — already holds
/// the control token, so speaking to the assistant is Control's (and Admin's).
const RUN_CREATING_ROUTES: &[(Method, &str)] = &[
    (Method::POST, "/runs"),
    // A job is several runs over one worktree, so it belongs to the scope that buys runs rather
    // than to a scope of its own. What matters more is where it is NOT: `Scope::Run` reaches only
    // its four named routes, so an autonomous run cannot ask for a job — and it must never be able
    // to. Each job starts runs, and a run that could start jobs would be a self-replication machine
    // that no brake in this house counts, because none of them counts recursion. That is the same
    // escape `runs.rs` describes closing for `POST /runs`.
    (Method::POST, "/jobs"),
    (Method::POST, "/webhooks/push"),
    (Method::POST, "/presets/{id}/run"),
    (Method::POST, "/email/triage"),
];

/// PURE: whether `scope` may perform `method` on `path`.
///
/// One table rather than a capability declared beside each route: this is a safety boundary, and a
/// boundary you have to reconstruct by reading forty route definitions is one nobody audits. A new
/// route is unreachable by a scoped key until someone adds it here on purpose.
///
/// Visible to the crate's tests so a module that ADDS routes can assert its own absence from a
/// scope's table where those routes are written — `team_trigger` does exactly that. The boundary is
/// still decided only here; being readable from a test is what makes forgetting to add a route
/// fail somewhere other than production.
#[cfg_attr(test, allow(dead_code))]
pub fn permits(scope: &Scope, method: &Method, path: &str) -> bool {
    grants(scope, method, path, Target::Path)
}

/// PURE: whether `scope` may perform `method` on the route TEMPLATE axum actually dispatched to.
///
/// This is what the middleware asks, and it is stricter than `permits`. A concrete path cannot
/// tell `/runs/awaiting-approval` (a route of its own) from `/runs/{id}` called with the run id
/// `awaiting-approval`: both are two segments, and a `{param}` in a table matched any non-empty one
/// — so a council or team key holding `/runs/{id}` reached `/runs/awaiting-approval`. The template the router chose carries no such ambiguity: a `{param}`
/// in a table matches only a `{param}` in the template, and a literal only the same literal.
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

/// The ONLY first path segments a remote device may reach. Derived from what the phone UI calls:
/// the read tables' families (status, health, projects, runs, ...) plus the run-launching ones
/// (`jobs`, `presets`), and the VCS queue (`vcs`, owner's call 2026-10-28). Everything else is refused to read-only and run-creating devices; an
/// Admin device additionally reaches [`REMOTE_ADMIN_SEGMENTS`]. A new route family is therefore
/// closed to devices until someone adds it to one of the lists on purpose.
///
/// Within an allowed segment the device is still graded as the API token of its level, so a
/// read-only device never reaches a write even under `projects`.
const REMOTE_ALLOWED_SEGMENTS: &[&str] = &[
    "status",
    "health",
    "concurrency",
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

/// First path segments reachable ONLY by an Admin-level device (owner decision 2026-10-29: an
/// admin device is the owner working from another machine, with everything still running on the
/// host). These are the families the desktop shell calls to do its work (chats under `assistant`,
/// files, knowledge, teams, mail, calendar, voice, ...). Read-only and run-creating devices never
/// reach them. An admin device is still graded by `grants(&Scope::ApiToken(Admin), ..)`. An explicit
/// list, so a new route family stays closed to devices until someone adds it here on purpose.
const REMOTE_ADMIN_SEGMENTS: &[&str] = &[
    "agents",
    // An area's principles and exam: the owner's own knowledge, like `knowledge` and `teams`.
    "areas",
    "assistant",
    // Admin-only on a paired device: no route is read-only or run-creating, and a future GET must
    // not open it to lower levels by accident.
    "backlog",
    "calendar",
    // Read-only status/banner of the OS sandbox; no route changes the switch.
    "sandbox",
    "capture-requests",
    "contacts",
    "context-refs",
    "council",
    // Admin-only on a paired device (work-decision queue).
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
    "owner-notes",
    "pii",
    "quota",
    "settings",
    // Admin-only on a paired device (scan, extraction, audit and dependency work).
    "specs",
    "team-actions",
    "team-runs",
    "team-triggers",
    "teams",
    "themes",
    // Admin-only on a paired device (tree decision queue: the owner answering from another machine).
    "tree-decisions",
    "voice",
    "waiting",
    "web",
    // Admin-only on a paired device: the machine-default mode of a workflow parameter, the
    // owner door beside `settings` (the per-project routes live under `projects`).
    "workflow-params",
    "workflows",
    "worktrees",
];

/// First path segments refused to every remote device whatever its level (the hard-deny set, plus
/// families the shell never calls), written out so the classification is total: the guard test
/// fails on a route prefix in none of [`REMOTE_ALLOWED_SEGMENTS`], [`REMOTE_ADMIN_SEGMENTS`] and
/// this list. The hard-deny set is host-only by nature: the shutdown/update handshake (`daemon`,
/// `system`), machine settings and secrets (`config`), backups (`backup`, `backups`), credential
/// minting (`api-tokens`), sidecar control (`sidecars`), messaging identity pairing (`channels`),
/// the whole remote owner surface including `/remote/pair` (`remote`) and live browser pixels
/// (`browser`). The rest are families the desktop shell never calls over the API (`chats` is only a
/// shell page route; the chat API is `assistant`). `tasks` is the claim board agent sessions
/// coordinate through; a device takes no part in it. `remote_device_permits` refuses these and
/// anything unlisted alike; the list exists so that choice is always explicit. Only the guard test
/// reads it, since the gate itself is an allow-list.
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

/// First path segments an OWNER device reaches on top of the Admin ones: the owner's own laptop
/// doing what only the host did until now (secrets and machine settings under `config`, backups,
/// sidecars, the shutdown/restart/update handshake, messaging identity pairing, remote device
/// management, minting API tokens, the live browser). Every one of them is also in
/// [`REMOTE_DENIED_SEGMENTS`], which stays the list for the non-owner levels. The agent-only
/// families (`tasks`, `hooks`, `admission`, `verify`, ...) are in neither list for an owner: an
/// owner is the person, never an agent. Graded as the Admin token, like the admin segments.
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

/// First path segments no device reaches at any level, owner included, each with the reason. An
/// owner is the person; these belong to agent sessions or to the host's own plumbing. Together with
/// [`REMOTE_OWNER_SEGMENTS`] they make up [`REMOTE_DENIED_SEGMENTS`] exactly (the guard test pins
/// that), so a segment can only be refused with a written reason. `chats`, `routes` and
/// `team-recruits` are not agent surfaces; they are listed here because the shell never calls them
/// over the API, which is the same "no device has a use for it" answer.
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
/// The id travels in the token so the lookup is by primary key rather than by the secret itself,
/// which keeps the comparison in Rust — and constant-time — instead of in SQLite's `=`.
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

/// The id in `{id}` of `/<head>/{id}<tail>`, read off the real request path. `None` when the path
/// has another shape, or the id is empty or percent-encoded: the door only admits what it can read
/// back exactly.
fn tree_route_id<'a>(path: &'a str, head: &str, tail: &str) -> Option<&'a str> {
    let id = path.strip_prefix(head)?.strip_suffix(tail)?;
    (!id.is_empty() && !id.contains(['/', '%'])).then_some(id)
}

/// Whether a run key bound to a tree node may use a tree or node route: the autonomous tree run's
/// own door. Admits exactly `POST /trees/{id}/branch_start` for the tree its node belongs to, and
/// `PATCH /nodes/{id}` / `POST /nodes/{id}/close` for the node the run is bound to
/// (`work_nodes.run_id`, text), and `POST /nodes` when that node is an orchestrator (the handler
/// then requires `parent_id` to be that same node). Everything else on those families stays
/// refused, including `POST /trees`, `POST /nodes` from a leaf-bound run and `GET /nodes/active`,
/// and so does every error or a run bound to no node: the binding is the credential. `grants`
/// stays pure and lists none of these.
async fn tree_run_admits(
    pool: &sqlx::SqlitePool,
    scope: &Scope,
    method: &Method,
    matched: &str,
    path: &str,
) -> bool {
    let Scope::Run(run_id) = scope else {
        return false;
    };
    let tree_route = *method == Method::POST && matched == "/trees/{id}/branch_start";
    let update_route = *method == Method::PATCH && matched == "/nodes/{id}";
    let close_route = *method == Method::POST && matched == "/nodes/{id}/close";
    let open_route = *method == Method::POST && matched == "/nodes";
    if !(tree_route || update_route || close_route || open_route) {
        return false;
    }
    let bound: Result<Vec<(String, String, String)>, sqlx::Error> =
        sqlx::query_as("SELECT id, root_id, kind FROM work_nodes WHERE run_id = ?")
            .bind(run_id.to_string())
            .fetch_all(pool)
            .await;
    let Ok(bound) = bound else {
        return false;
    };
    if open_route {
        return bound
            .iter()
            .any(|(_, _, kind)| kind == crate::work_nodes::KIND_ORCHESTRATOR);
    }
    if tree_route {
        let Some(tree) = tree_route_id(path, "/trees/", "/branch_start") else {
            return false;
        };
        for (_, root_id, _) in &bound {
            let owns: Result<Option<i64>, sqlx::Error> =
                sqlx::query_scalar("SELECT 1 FROM tree_jobs WHERE id = ? AND root_node_id = ?")
                    .bind(tree)
                    .bind(root_id)
                    .fetch_optional(pool)
                    .await;
            if matches!(owns, Ok(Some(_))) {
                return true;
            }
        }
        return false;
    }
    let node = if update_route {
        tree_route_id(path, "/nodes/", "")
    } else {
        tree_route_id(path, "/nodes/", "/close")
    };
    node.is_some_and(|node| bound.iter().any(|(id, _, _)| id == node))
}

/// A team run's key and the secret to store for it: `team:<team_run_id>.<secret>`.
///
/// The prefix is not decoration. `resolve` picks the table by prefix — `api:` for durable keys, a
/// service name for sidecars, and anything numeric for a run — and a TEXT team-run id would either
/// collide with the numeric branch or resolve nowhere. `team:` follows the shape `api:` already
/// established, so the comment saying the prefix "picks the table without a second marker" now
/// names four families instead of three.
pub fn mint_team_token(team_run_id: &str) -> (String, String) {
    let secret = mint_secret("team");
    (format!("team:{team_run_id}.{secret}"), secret)
}

/// A process the daemon launches and hands a key of its own, rather than the control token.
///
/// The telegram sidecar deliberately keeps the control token: it is the user's remote control — it
/// approves proposals, works the kill switch and cancels runs, the same surface the shell has — so
/// an allowlist for it would be all of Control minus a handful of routes, which reads like a
/// boundary without being one. Narrowing it means first deciding what a chat message is allowed to
/// do, and that is a product decision, not a plumbing one.
///
/// `Council` is not a sidecar and belongs here anyway, because what this enum actually enumerates is
/// "a subprocess of ours that must not hold the controls". A council seat is an agent CLI the daemon
/// spawns, and the argument for scoping its key is stronger than the email sidecar's: there are up
/// to eight of them at once, each one a model deciding what to call next.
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

/// Mints a sidecar's key and stores it, replacing whatever the previous daemon left behind.
///
/// Returns what goes in the sidecar's environment. Called before the sidecar is spawned — a key
/// stored afterwards would 401 whatever the sidecar did first.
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

/// Mints a conversation's key and stores it, retiring whatever the process before it was given.
///
/// Async and storing, like `mint_service_token` and unlike `mint_run_token`, because there is no row
/// of its own to hang the secret on: a conversation outlives every one of its turns, and the turn
/// rows come and go underneath it.
///
/// Called before the CLI is spawned. A key stored afterwards would 401 whatever the process did
/// first, and the first thing a rooted turn does is ask the gate about its first tool call.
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

/// [`try_resolve`] with a database failure folded into "authenticates nothing" — the shape every
/// test of the credential families asserts against.
#[cfg(test)]
async fn resolve(state: &AppState, presented: &str) -> Option<Scope> {
    try_resolve(state, presented).await.ok().flatten()
}

/// Resolves a presented bearer to a scope: `Ok(None)` if it authenticates nothing, `Err` if the
/// database could not be asked. The two are kept apart because they mean opposite things to the
/// caller: a mismatch is a refusal, while a locked or exhausted pool says nothing about the key,
/// and answering it with 401 would make a run's hook treat a valid key as revoked.
async fn try_resolve(state: &AppState, presented: &str) -> Result<Option<Scope>, sqlx::Error> {
    // Constant-time compare: `==` on the token short-circuits at the first differing byte, timing
    // which leaks the secret's content one byte at a time. `ct_eq` only short-circuits on a length
    // mismatch, and the length is not the secret.
    if bool::from(presented.as_bytes().ct_eq(state.token.0.as_bytes())) {
        return Ok(Some(Scope::Control));
    }

    // Read whole, before the split every other family shares, and split from the RIGHT. The
    // others take everything before the FIRST dot as their prefix, which is safe for a fixed
    // service name and for an integer, and is not safe for a conversation id: ids are UUIDs today,
    // but a dotted one would silently become somebody else's lookup rather than a failed one. The
    // secret is `mint_secret`'s `nos_<kind>_` plus alphanumerics (or, for a key minted before the
    // prefix, the alphanumerics alone) and can never hold a dot, so the last one is
    // always the separator.
    // `assistant:` shares the conversation's stored secret with `chat:` and stops at the match.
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
        // The secret first, and the conversation's state only after it matches. Resolving the run
        // first would answer a caller holding no secret at all — whether this conversation is
        // busy — by how long the refusal took. The task lookup below is chat state too, so it also
        // comes after the secret.
        if !stored.is_some_and(|s| bool::from(secret.as_bytes().ct_eq(s.as_bytes()))) {
            return Ok(None);
        }
        if assistant {
            return Ok(Some(Scope::Assistant));
        }
        // Resolved when presented rather than when minted, which is the whole reason this family
        // exists. A CLI kept alive across turns is handed its environment once, at spawn, so a key
        // naming the turn that spawned it would still name that turn five turns later — wrong
        // attribution, and a run key that never dies.
        //
        // A running turn first. Otherwise the newest live task's launcher, and only while a live
        // process of THIS chat served it: a `running` row alone is never enough, because the row can
        // outlive the process that held the task. Between turns with no live task, nothing — that is
        // the rule `runs.token` already follows, kept rather than weakened. Every refusal is
        // `Ok(None)`; only a failed query is an `Err`.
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

    // `api:<name>` contains a colon: it is neither the integer prefix of a run nor any service
    // name (service names are fixed enum values), so the three credential families cannot collide.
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

    // `team:<id>` contains a colon for the same reason `api:<name>` does, and the id is TEXT, so
    // without the prefix it would either be read as a service name or fail the integer parse below.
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

        // A team token dies with its run, for the reason the run branch below gives and more so: it
        // lives for hours and crosses dozens of subprocesses, which makes it the longest-lived key
        // in the house and the one that most needs the rule. `team::is_live` rather than a fourth
        // copy of the state list.
        if !crate::team::is_live(&run_state) {
            return Ok(None);
        }
        return Ok(bool::from(secret.as_bytes().ct_eq(stored.as_bytes()))
            .then_some(Scope::TeamRun(team_run_id.to_owned())));
    }

    // A service name never parses as an integer and a run id always does, so the remaining prefix
    // picks the table without a second marker to keep in sync.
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

    // A run token dies with its run. Otherwise a finished run's environment — still sitting in a
    // log, a crash dump, or a child process that outlived the CLI — would stay a working key long
    // after the run it belonged to stopped being governed by anything.
    if status != "running" {
        return Ok(None);
    }
    // `None` is every row written before migration 0022 and every orchestrator turn: no stored
    // secret, so nothing to match, so the token authenticates nothing.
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

    // 403 rather than 401: the caller authenticated, it is simply not allowed here. Warned rather
    // than silently refused, because a run reaching for a control route is the exact signature of
    // the thing this scope exists to stop, and it should be visible when it happens.
    // Graded against the route the router chose, not the path the client typed: see
    // `permits_route` for the over-grant the raw path allowed. A request that matched no route has
    // no template and falls back to its path — it is headed for a 404 either way.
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
    // The tree-run door: an autonomous tree run's key on its own tree's branch_start and on its
    // own node's update and close, decided by the run's `work_nodes` binding.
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
    // Cross-channel isolation (§7.3): a channel key reaches only its own `/channels/<id>/` routes.
    // The one 403 of this middleware that carries a body, so an adapter wired to the wrong channel
    // can tell a misconfiguration from a missing grant.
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

    // Any admitted request of a channel key is a sign of life for that adapter, not only the
    // long-poll (E.9). Refusals above never reach this line.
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
        // Run tokens are resolved against the `runs` table, so this can no longer be a bare pool.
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
            // A stand-in, like the gate route below: this file's tests are about who may reach a
            // path, and the path is what `permits` matches on.
            .route("/runs/{id}/stop", get(|| async {}))
            .route("/jobs", get(|| async {}).post(|| async {}))
            .route("/webhooks/push", post(|| async {}))
            .route("/presets", get(|| async {}).post(|| async {}))
            .route("/presets/{id}/run", post(|| async {}))
            .route("/assistant/message", post(|| async {}))
            // Literal siblings of `/runs/{id}`, mounted so the tests that
            // they do NOT inherit the parameterised grant are answered by `require_token` rather
            // than by the router not knowing the path.
            .route("/assistant/chats", get(|| async {}))
            .route("/assistant/search", get(|| async {}))
            .route("/assistant/ide-sessions", get(|| async {}))
            .route("/runs/awaiting-approval", get(|| async {}))
            .route("/proposals", get(|| async {}))
            // Stand-ins for the live fleet tree: these tests are about who may reach a path, and
            // the path is what `permits` matches on.
            .route("/fleet/live", get(|| async {}))
            .route("/fleet/nodes/{id}/transcript", get(|| async {}))
            .route(
                "/fleet/pins/{root_id}",
                post(|| async {}).delete(|| async {}),
            )
            // A stand-in for the real gate route: these tests are about who may reach it, and the
            // path is what `permits` matches on.
            .route(HOOK_ROUTE, post(|| async { "decided" }))
            .route(ASK_WAIT_ROUTE, post(|| async { "waited" }))
            .route(POSTTOOLUSE_ROUTE, post(|| async { "recorded" }))
            .route(NODE_GATE_ROUTE, post(|| async { "gated" }))
            .route(NODE_GATE_POST_ROUTE, post(|| async { "gated-post" }))
            .route(FINDING_ROUTE, post(|| async { "noted" }))
            .route("/proposals/{id}/approve", post(|| async {}))
            .route("/worktrees/{run_id}/release", post(|| async {}))
            // All three, because the point of the test below is that they are graded differently:
            // reading a ticket or the queue is a read, submitting work is not, and waiting is a read
            // that is refused anyway for holding the connection.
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
            // The five a team run reaches beside `/files`, plus the one it must never reach.
            // `/email/{id}` sits beside `/email/{id}/attachments` on purpose: the table is matched
            // segment by segment, so a scope holding the shorter pattern must not inherit the
            // longer one.
            .route("/email/queue", get(|| async {}))
            .route("/email/{id}", get(|| async {}))
            .route("/email/send", post(|| async {}))
            .route("/web/search", post(|| async {}))
            .route("/web/read", post(|| async {}))
            .route("/loadout/tool-requests", post(|| async {}))
            // The tree and node routes, mounted so the tree-run door's refusals are refusals of
            // routes that exist rather than 404s.
            .route("/trees", post(|| async {}))
            .route("/trees/{id}/branch_start", post(|| async {}))
            .route("/nodes", post(|| async {}))
            .route("/nodes/active", get(|| async {}))
            .route("/nodes/{id}", axum::routing::patch(|| async {}))
            .route("/nodes/{id}/close", post(|| async {}))
            // A stand-in: the door is decided by the run's `run_loadout` row, not by a scope table.
            .route("/context/read", post(|| async {}))
            .route("/team-files/read", post(|| async {}))
            // Registered with both methods, so the negative assertion below — a department may POST
            // an action and may not LIST the queue — is answered by `permits` rather than by the
            // router not knowing the path.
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
            // The browser pillar, mounted so the refusals below are refusals of a route that
            // exists. Without these the assertions would pass against a 404 that never reached the
            // classifier, which is the shape of a test that stops noticing.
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
            // The remote owner surface and its device-facing routes, plus the owner-only families
            // the deny list names, so the refusals below are refusals of routes that exist.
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

    /// A team run in the state a real one is in while its specialists work, with the whole chain
    /// above it — agent, team, run — written out rather than faked.
    ///
    /// The chain is spelled in full even though this pool has foreign keys off, so that the day
    /// somebody turns them on here these tests do not become the ones that mysteriously fail.
    /// Returns what a specialist's CLI would find in its environment.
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

    /// Route templates under each owner segment, taken from `REMOTE_OWNER_ONLY` and the restart
    /// route added later.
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

    /// Every entry names a route the daemon really registers, with that method: the table cannot
    /// drift into protecting a path nobody serves while the real one is left open. Read from the
    /// production source the way `every_route_prefix_is_classified_for_remote_devices` reads it.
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

    /// `vcs` is open to devices (owner's call 2026-10-28) but still graded by level: a read-only
    /// phone lists and reads queue requests, never waits on one, submits one or approves one.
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
    /// nobody listed are refused to every level. (`loadout` and `files` moved to
    /// [`REMOTE_ADMIN_SEGMENTS`] on 2026-10-29, so they are refused only below Admin; see
    /// `remote_non_admin_devices_do_not_reach_admin_segments`.)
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

    /// Real route templates of working surfaces an Admin device reaches (owner decision
    /// 2026-10-29): chat API (`assistant`), files, knowledge.
    const REMOTE_ADMIN_WORKING_ROUTES: &[(&str, &str)] = &[
        ("GET", "/assistant/chats"),
        ("POST", "/assistant/chats"),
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

    /// Each refusal inside an admin segment names a route the daemon really registers and is
    /// refused at every level: a renamed handler must not leave a refusal pointing at nothing while
    /// the new path falls through to the admin grant.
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

    /// The per-conversation compaction switch sits under `assistant`, so it is classified by the
    /// segment lists and needs no entry of its own: only an Admin device reaches it, and no scoped
    /// API token (read-only or run-creating) has it in a table. Pinned because a future table entry
    /// would quietly open a chat write to keys minted for reading.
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

    /// Owner decision: a remote device with the Admin role may read and edit `/settings`; the lower
    /// roles may not, reads included (a settings document holds shortcuts, accounts and gate
    /// commands). Every route the settings router registers is covered.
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
    /// router, so this scans the sources under `core/src` for `.route(` followed by a `"/..."`
    /// literal (production code only: each file is cut at its first `#[cfg(test)]`), at test time
    /// so a new file is covered without touching this test. A new route family fails here until it
    /// is put in one list on purpose.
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

    /// The three lists are pairwise disjoint, and the hard-deny set (owner decision 2026-10-29)
    /// never leaks into the allowed or admin lists.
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

    /// An autonomous run in a tree may start child branches of ITS OWN tree: the run key of a run
    /// bound to a node of tree X is admitted on `/trees/X/branch_start`, and refused (403) on the
    /// branch_start of another tree. Fails today: `grants` lists no tree route for `Scope::Run`.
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

    /// A tree run closes and updates ITS OWN node, and no node of another tree. Fails today for the
    /// same reason: no `/nodes*` route is open to `Scope::Run`.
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

    /// A leaf cannot open nodes (Spec acceptance 4).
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
        // Passes before the feature exists, by design: it pins that the tables stay pure and the
        // loadout door is decided elsewhere.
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

    /// The new door, checked the same way `rejects_missing_token` checks every other one: a hook
    /// call reporting an outcome is exactly as unauthenticated without a bearer token as any other
    /// request, and this route must not have grown an exception for it.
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

    /// A database that cannot be asked says nothing about the key, so it must not answer as if the
    /// key were wrong: 401 makes a run's hook treat a valid key as refused and block the call. A
    /// closed pool stands in for a locked or exhausted one; an unknown key stays a plain 401, and a
    /// bearer that needs no lookup at all is unaffected by the outage.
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

    /// The whole point of the scope. A `worktree` or `shadow` run has a Bash tool and the classifier
    /// permits `echo $NUCLEOS_DAEMON_TOKEN`, so whatever is in its environment must be assumed
    /// published. What it opens is seven routes: three are the same conversation about its own tool
    /// calls, the fourth leaves one evidenced fact inside its own job, the next two ask the daemon
    /// to verify a worktree and read the ticket back, and the last files a workflow ledger record
    /// against that worktree.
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
        // The second half of that same question. The gate answers in milliseconds because the hook
        // can only wait five seconds; a call somebody has to say yes to comes back here instead, and
        // this call blocks until they do.
        assert_eq!(
            status_of(&app, "POST", ASK_WAIT_ROUTE, &run_token).await,
            StatusCode::OK,
            "a run must be able to wait for the answer it was told to wait for"
        );
        // The third leg: reporting back what the tool call it asked about actually did.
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

    /// The door a job route must never open: an autonomous run asking for a job.
    ///
    /// Each job starts runs, so a run that could start jobs is a self-replication machine — and not
    /// one brake in this house counts recursion. The budget counts dollars, the WIP limit counts
    /// unreviewed proposals, and the slot ceiling counts pieces of work in flight.
    ///
    /// **Honest note on what this test is worth.** It passes before `POST /jobs` was added to any
    /// table as well as after, because `permits` gives `Scope::Run` a small, named list of routes
    /// (`HOOK_ROUTE`, `ASK_WAIT_ROUTE`, `POSTTOOLUSE_ROUTE`, `FINDING_ROUTE`) and everything else is
    /// refused by construction. So it did not drive the change and it is not evidence the change
    /// works — it is a pin, and its value is the day somebody widens `Scope::Run` further and has
    /// to decide, in front of this assertion, whether jobs are on the list. The test that DID have
    /// to fail first is the one below it.
    #[tokio::test]
    async fn a_run_token_cannot_ask_for_a_job() {
        let state = test_state("control-token").await;
        let (_, run_token) = running_run_with_token(&state).await;
        let app = protected_router(state);

        // 403 rather than 401: it authenticated perfectly well. It is simply not something that
        // gets to ask for a night's work.
        assert_eq!(
            status_of(&app, "POST", "/jobs", &run_token).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(&app, "GET", "/jobs", &run_token).await,
            StatusCode::FORBIDDEN
        );
    }

    /// The agent catalogue is the owner's, and stays that way by being in no scope table. Asserted
    /// rather than left to the absence of a line, because an absence does not fail when it ends.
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

    /// The grant that this change actually makes, and the one that failed before it.
    ///
    /// A job is several runs over one worktree, so the key that buys runs buys it. Asserting the
    /// refusals beside it is what stops this from reading as "run-creating became admin".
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

    /// A run's environment outlives the run — in a log, a crash dump, a child process that survived
    /// the CLI. The key must not.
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

    /// A CLI kept alive across turns is handed its environment once, at spawn, so a key naming the
    /// turn that spawned it would still be presented five turns later. This key names the
    /// CONVERSATION and is resolved, when presented, to whatever turn of it is running — so what
    /// the gate is told is what is actually happening, not what was happening at spawn.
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

    /// The rule `runs.token` follows, kept rather than weakened: between turns there is nothing for
    /// this key to name, so it authenticates nothing. A living process idling between turns holds a
    /// key that opens no door until somebody speaks to it again.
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

    /// Two conversations answering at once is the ordinary case, not the exotic one. A key that
    /// resolved to "some running assistant turn" would let either of them act as the other.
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

    /// A process that died leaves its secret in whatever outlived it. The successor's spawn must
    /// take that key out of service, which is why minting replaces rather than adds.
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

    /// Every other family takes what is before the FIRST dot as its prefix. A conversation id is
    /// the one prefix a person could one day choose, so this family splits from the right — and a
    /// dotted id must resolve to itself rather than to a truncated stranger.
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

    /// It resolves to `Scope::Run`, so it inherits that scope's one route and nothing else. Asserted
    /// rather than assumed: this key is carried by turns that DO have Bash, Read and Write, which is
    /// exactly the population that could look at its own environment and try the rest of the house.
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
        // 403 and not 401, for the reason the run token's own test gives: it authenticated. Which
        // is the point being asserted — it authenticates as a RUN, and a run may not approve.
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

    /// A stop report is a read of rows that already happened, not an action — so the weakest key
    /// reaches it, the same as `GET /runs/{id}` beside it in the table.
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

    /// §11 item 9, asked of a real token through the real middleware rather than of `permits`.
    ///
    /// The unit test above and this one are not the same assertion twice. `permits` answers about a
    /// PATTERN; a request carries a path, and between them sit the token store, the middleware and
    /// axum's matcher. A route graded correctly in the table and mounted where the matcher never
    /// hands it that pattern would pass the test above and `401` here.
    ///
    /// The write beside it is what makes the read mean anything: the same key must NOT be able to
    /// cancel the run it can read about.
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
    /// The same deliberate omission `POST /runs/{id}/message` is documented for above
    /// `RUN_CREATING_ROUTES`, and for the same reason. A run-creating key authorises the prompt it
    /// supplies at the moment it supplies it; a message leaving this machine under the owner's own
    /// address is not something that key ever bought, and it is the one act in this pillar the
    /// mailbox's owner cannot undo. The email sidecar is on the list too, and is the sharpest case:
    /// it is the process that parses MIME written by strangers, so it must not hold the key to the
    /// route that replies to them.
    ///
    /// Asserting the two tables' membership as well as `permits` is the point — the rule here is an
    /// absence, and an absence is what a later edit adds a line to without noticing.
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
    /// Written here rather than beside the handlers because `protected_router` and `status_of` are
    /// private to this module — and because nothing else would catch the mistake. Nothing in the
    /// crate links `build_router` to these tables: the exactness test above walks `READ_ONLY_ROUTES`
    /// and never the axum router.
    ///
    /// Note which direction the danger runs. `permits` is default-deny, so a route added to
    /// `http.rs` and forgotten here is *over*-protected — reachable only by Control and Admin, which
    /// is annoying rather than dangerous. The dangerous edit is the opposite one: adding a line to
    /// the table for a route that should not have been graded a read. That is what these assertions
    /// pin, and `/wait` below is the one most likely to attract it.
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
        // The route the table's comment spends six lines justifying, and the only one whose
        // exclusion is a judgement rather than a category: it reads the same row as `{id}`, so
        // nothing about *what* it returns argues for refusing it. What argues is that it holds the
        // connection for up to 45 seconds. Without this assertion, adding it to READ_ONLY_ROUTES
        // some later afternoon would be a green-suite change.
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
    /// The two travel together on the canvas — the header shows occupancy and budget side by side —
    /// and that is why it is worth saying they are not the same grade. `GET /autopilot/budget` is
    /// outside this table on purpose, together with reading the kill switch, because the package
    /// treats the control commands as one family.
    #[test]
    fn reading_capacity_is_a_read_and_reading_the_budget_is_not() {
        let scope = Scope::ApiToken(ApiTokenLevel::ReadOnly);
        assert!(permits(&scope, &Method::GET, "/concurrency"));
        assert!(!permits(&scope, &Method::GET, "/autopilot/budget"));
    }

    /// Reading the day and reading where the owner stopped are reads; moving the marker is not.
    ///
    /// The POST changes nothing but a number, and it is still outside the table: what the owner has
    /// seen is the owner's to say, and a script holding a read-only key that could mark everything
    /// read would hide exactly the lines the page exists to surface.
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
            // The browser, all of it, including the two reads. `GET /web/pages` beside it IS an
            // allowlisted read, and the difference is what these routes disclose: the pages a
            // machine has fetched, against the list of hosts a person has accounts on and the
            // sessions currently open in their name.
            ("POST", "/browser/open"),
            ("POST", "/browser/act"),
            ("POST", "/browser/look"),
            ("POST", "/browser/revoke"),
            // The wheel. `/keep` is the one that grows the allowlist, and a read-only key reaching
            // it would be a read-only key granting a host permanent access to the profile that
            // holds the owner's logins.
            ("POST", "/browser/forget"),
            ("POST", "/browser/handoff"),
            ("POST", "/browser/return"),
            ("POST", "/browser/keep"),
            ("GET", "/browser/sessions"),
            ("GET", "/browser/sites/demo"),
            // Withdrawing a write grant, and the record of what was written with it. The
            // record is the sharper of the two: the site list says which hosts a person has
            // accounts on, and this says which forms their own identity was used to submit.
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
            // An orchestrator turn holds the control token: see `RUN_CREATING_ROUTES`'s doc.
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
    /// A council seat is refused every action three times over, and two of those refusals depend on
    /// something cooperating: `ToolPolicy::McpOnly` on the CLI enforcing its own restriction, and
    /// the `PreToolUse` hook firing at all — which it only does if the `.claude/settings.json`
    /// resolved from the run's working directory registers it, and a seat has no working directory.
    /// This one depends on nothing. With this key, `POST /runs` is 403 whatever the model decided
    /// and whatever the CLI did or did not enforce.
    #[tokio::test]
    async fn the_councils_key_reads_and_cannot_start_anything() {
        let state = test_state("control-token").await;
        let token = mint_service_token(&state.pool, Service::Council)
            .await
            .unwrap();
        let app = protected_router(state);

        // What `mcp_tools::COUNCIL_TOOLS` advertises, and it must actually work — a tool that
        // always 403s costs a seat a round and tells it something is broken.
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
        // A council cannot convene a council. Nothing in the design wants recursion, and no brake
        // in this house counts it.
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
    /// Entry-by-entry and not a spot check, for the reason `COUNCIL_ROUTES` and `EMAIL_ROUTES` are
    /// asserted the same way: the table IS the boundary, so any future addition to it has to walk
    /// past this test on purpose. The negatives below are complement and not guard — "no team route
    /// is a run-creating route" covers six entries and would not catch a `POST /email/send`.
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
    /// Three groups, and each is a decision rather than an oversight. The acts — starting a run,
    /// starting a job, sending mail, queueing a merge, deleting the owner's folder. The council's
    /// two that deliberately did not transfer — the budget and the kill switch, because a
    /// department is not convened to answer about the machine. And the gate, which is absent from
    /// both scopes' tables because `hooks::pretooluse_decision` validates the body's `run_id`
    /// against the token only for `Scope::Run`, so a second scope on that route could name somebody
    /// else's run.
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
            // The reason `TEAM_ROUTES` is a list of PAIRS. `/files` is registered with both a GET
            // and a DELETE on the same path, so a table of paths alone would have handed a
            // department the deleting of the owner's folder along with the listing of it.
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

    /// The route that leaves the machine is in NEITHER table, asserted as membership rather than
    /// through a request, so that adding it to one of them fails here instead of in production.
    ///
    /// Its sibling `POST /vcs/requests` is asserted beside it, because the argument is one argument
    /// and a test that made it about only the new route would let somebody "fix" the old one.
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

    /// An assistant turn is the orchestrator: an `McpOnly` turn is spawned with the control token,
    /// and the body's `origin` can ask for a rooted one with Bash. So a key narrower than Control
    /// must not be able to start one — asserted as membership, the way the test above is, because
    /// the mistake it catches is somebody filing this route beside `/runs` again.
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
    /// The pull routes spend this machine's bandwidth and disk — a model is gigabytes — on a name
    /// in a request body, and they are reachable by the human's own key and nothing else. An
    /// autonomous run that could reach them could fill the disk between one gate check and the
    /// next, and it would do it through a route that looks like a preference rather than an action.
    ///
    /// Asserted as MEMBERSHIP and not through a request, the same way
    /// `the_routes_that_leave_the_machine_are_in_no_scope_table` above is: `permits` is
    /// default-deny, so both routes are already out of reach the moment they are written — which
    /// means the mistake this test catches is not forgetting to add them to a table, but somebody
    /// later adding them to one. `GET` is listed beside `POST` deliberately: reading the progress
    /// of a download is harmless on its own, and that is exactly the argument that would get it
    /// graded a read and put in `READ_ONLY_ROUTES`, one line above the route that starts it.
    #[test]
    fn the_pull_routes_are_out_of_an_agents_reach() {
        // `size` is here for the same reason `GET pull` is. It downloads nothing and reads a public
        // catalogue, which is precisely the argument that would get it graded harmless — and what
        // it actually reports is what this machine has and what it could hold, next door to the
        // route that spends the disk. It is also the door the pull's own refusal consults.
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

    /// The economy and the boundary must cover the same set, and here is where they are held to it.
    ///
    /// `mcp_tools::TEAM_TOOLS` narrows what the model is offered; `TEAM_ROUTES` decides what the key
    /// reaches. Divergence is silent in both directions and expensive in both: a tool offered and
    /// refused is a rain of 403s nobody traces to its cause, and a tool refused but permitted is a
    /// boundary nobody is exercising.
    ///
    /// The map is written out here because there is no tool→route mapping anywhere in the crate to
    /// derive it from — the correspondence lives inside the bodies of `daemon_client.rs`, and for
    /// `vcs_ticket` it is not even a function of the name (`ticket_path(id, wait)` yields two
    /// different routes, one permitted and one refused on purpose). A hand-written map has to be
    /// maintained; the two assertions below are what make forgetting to fail loudly.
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

    /// The pin that says this scope did not widen the run token beyond its seven named routes.
    ///
    /// `Scope::Run`'s doc claims it is "good for exactly seven routes", and other comments in this
    /// file lean on that being true. A new scope is exactly the change that makes somebody widen
    /// the old one by accident.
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

    /// The fourth door of the same tool call: a run waits for machine capacity here after the gate
    /// allowed. By POST only, and a literal path: nothing underneath it is granted.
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

    /// A job node verifies its own worktree through the daemon, so the run key reaches the two
    /// verify routes, and by POST only: the status route takes a body so that one literal path
    /// grants it, the same reason `FINDING_ROUTE` is a POST. The workflow record route rides with
    /// them: it files against the same worktree, and by POST only as well.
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

    /// A plain worktree run's box is pre-approved for `verify`, `verify_status` and `record` only,
    /// and its key is what the box's daemon calls carry: the doors of the launch and work-node tools
    /// that the same server still announces stay shut to it.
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

    /// The person's own notes are in no route table, so default-deny leaves them to the two scopes
    /// that are not table-bound. Written against the paths, not the tables, so adding one of these
    /// routes to a table by mistake fails here. (Named without the module's own name on purpose:
    /// a source scan in the notes module itself forbids any other file from mentioning it.)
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

    /// The fence stays a read. A boundary a reader cannot see is a boundary nobody can argue with,
    /// and seeing it is not permission to cross it.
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

    /// A project's commands are the owner's, to read and to run.
    ///
    /// The run route spawns a process of the project's own choosing, which is plainly not a read.
    /// The **listing** is out of the table too, and that is the half worth an assertion: it is the
    /// same class of information `GET /projects/{id}/rules` holds — what this project runs on its
    /// own — and that route has always been Admin's. It also names which commands are marked
    /// runnable by an agent, which is a map of the surface rather than a fact about the code.
    ///
    /// Membership rather than a request, like `POST /email/send` and the `/settings` routes
    /// above: `permits` is default-deny, so these are safe today by being nowhere. What that does
    /// not survive is somebody filing them beside the seven `/projects/{id}/…` reads that share
    /// their prefix, which would read as consistency.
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

        // And the one that matters most, asked as a request: a run's key opens exactly the safety
        // gate, so `runnable_by` is belt and braces rather than the only thing standing here.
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
    /// These twelve routes are the only way into the four tables `project/policy.rs` holds: what a
    /// project's worktrees may run unattended, what the GitHub manager may do on its remote, and
    /// what the shared git queue may do on its repository, and where a landing may be sent. **They
    /// are a live autonomy control, not a configuration edit.**
    /// The hook reads those tables per decision and caches nothing, so a single `allow` row written
    /// through `POST /projects/{id}/shell-rules` binds the very next tool call of every in-flight
    /// run of that project — no restart, no second confirmation, and no moment at which a person is
    /// shown what widened. A key that could write one is a key that can rewrite its own authority,
    /// which is a strictly larger power than anything a scoped key is sold as buying.
    ///
    /// Asserted as membership rather than through a request, like the `/settings` routes and
    /// `POST /projects/{id}/commands` above and for the same reason: `permits` is default-deny, so
    /// these routes are safe TODAY by being in no table. What that does not survive is somebody
    /// filing the four GETs beside the `/projects/{id}/…` reads that share their URL prefix, which
    /// would read as tidying up rather than as a decision. This is the test that says no.
    ///
    /// **The three scopes below are not decoration, and `Scope::Run` alone would prove nothing.**
    /// That arm consults no table at all — it is a fixed `match` over two routes — so it would go on
    /// passing with all twelve of these in every table. `ApiTokenLevel::ReadOnly` and
    /// `ApiTokenLevel::RunCreating` are the two that actually read `READ_ONLY_ROUTES`, which is
    /// where a tidying hand would put them.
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

        // The reads beside them stay reads. A boundary a reader cannot see is a boundary nobody can
        // argue with, and seeing it is not permission to cross it.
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

    /// Spec §9 and §11: both pipeline reads are reads, GET only.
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
    /// them to Admin and the control token (spec analytics-devtime §8).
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
        ] {
            assert!(permits(&reader, &Method::GET, path), "GET {path}");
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

    /// Which repository a project points at is in no scope table, and this is the closest call of
    /// the three.
    ///
    /// `GET /projects/{id}/github-repo` turns a project id into `owner/name`. It is not a secret —
    /// it is written in the repository's own `.git/config` — but it does disclose WHICH repository a
    /// registered project is, which is one sentence away from the class the twelve routes above are
    /// excluded under.
    ///
    /// **The honest case for the other answer, first, because it is a strong one.** The
    /// confidentiality delta of this route is *zero*. A `ReadOnly` key already holds
    /// `GET /projects/{id}/cat`, `inspect::cat` has no `.git` exclusion — only `grep`'s tree walk
    /// carries `SKIP_DIRS` — and `.git/config` is a path of `Normal` components that resolves inside
    /// the root, so `cat?path=.git/config` hands the same holder the same `origin` URL verbatim
    /// today. `GET /projects` even hands it the root to aim at. On the reasoning `worktree` and
    /// `blame` are listed under — *the holder can already read it, so withholding protects nothing* —
    /// this route belongs in the table, and that reading is written down here so the next reader
    /// weighs it rather than rediscovering it and assuming it was missed.
    ///
    /// **What settles it is that the disclosure is not the question.** Since the delta is zero,
    /// nothing is protected either way, and the decision falls to whether the grant has a use. It
    /// has none, and this route's own shape says so more sharply than the catalogue's does: it
    /// exists to name the repository that `POST /github/requests` will be sent, and that route is
    /// out of both tables because it LEAVES THE MACHINE. A key that may not reach GitHub has no use
    /// for the address of the repository to reach. Its only caller is the page, which holds
    /// `Scope::Control`; the three declaration routes it is drawn beside are themselves in no table,
    /// so a key that cannot read what a project has declared about its remote has no use for the
    /// remote's name either. Between a grant with a use and a grant without one, this table's own
    /// header decides it: it is deliberately not "every GET".
    ///
    /// **And it is why the route exists at all rather than riding on a read the page already
    /// makes.** `ProjectSummary` and `GET /projects/{id}/branches` were both candidates and both are
    /// in `READ_ONLY_ROUTES` — joining either would have made this grant by accident, as a side
    /// effect of saving a round trip. The placement decision and this one are the same decision.
    ///
    /// Membership rather than a request, like the twelve and the catalogue: `permits` is default-deny,
    /// so this is safe today by being nowhere, and what that does not survive is somebody filing it
    /// beside the `/projects/{id}/…` reads it shares a prefix with — on exactly the `cat` reasoning
    /// above, which is true and is not the point. That is the edit this test refuses.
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

        // And the two that act for the person do reach it, which is the half that makes the
        // exclusion a boundary rather than a route nobody can open.
        for scope in [Scope::ApiToken(ApiTokenLevel::Admin), Scope::Control] {
            assert!(
                permits(&scope, &Method::GET, "/projects/7/github-repo"),
                "{scope:?} opens the page this fact is for"
            );
        }

        // The neighbour it must not be filed beside, asserted rather than described: `github-ops` is
        // the other half of this page's reading of a project's remote, and it is out of every table
        // too. The day one of them is listed, they stop being a pair.
        assert!(!permits(
            &Scope::ApiToken(ApiTokenLevel::ReadOnly),
            &Method::GET,
            "/projects/7/github-ops"
        ));
    }

    /// The catalogue of DECLARABLE operations is in no scope table either, and the reason is not
    /// the one its twelve neighbours have.
    ///
    /// `GET /github/declarable-ops` is a read of compiled constants. It takes no project id, it
    /// touches no database, and its answer is a function of the binary — two callers on the same
    /// build get the same bytes. So the argument the twelve are excluded under does NOT transfer:
    /// nothing here decides what a project's runs may do unattended, and nothing here discloses one
    /// project's configuration, one repository, or one secret. On confidentiality alone this could
    /// be filed beside `/fleet/exclusions`, which is listed as describing the shape of the fleet
    /// while changing none of it. That is the honest case for the other answer, and it is written
    /// down so the next reader weighs it rather than rediscovering it.
    ///
    /// What settles it is that the grant would buy nobody anything. The caller this route was added
    /// for is the app, which holds `Scope::Control` and never consults these tables; no scoped key
    /// has asked for it. And its only use is the twelve routes above, every one of which a scoped key
    /// is refused — a key that cannot read what a project HAS declared has no use for the list of
    /// what MAY be declared, while what the list does give a holder is the exact vocabulary to aim
    /// at those routes with. Between a grant with a use and a grant without one, this table's own
    /// header decides it: it is deliberately not "every GET", because adding a route must not
    /// silently disclose it to every read-only key. `GET /vcs/requests/{id}/wait` is excluded on the
    /// same least-privilege reading, and `GET /assistant/tools` — compiled constants served for a
    /// picker, which is this route's twin in every respect — is in no table today.
    ///
    /// Membership rather than a request, like the twelve: `permits` is default-deny, so this is safe
    /// today by being nowhere, and what that does not survive is somebody filing a GET of constants
    /// in `READ_ONLY_ROUTES` because it plainly discloses nothing. That is the edit this test
    /// refuses, and the paragraph above is the argument it refuses it with.
    #[test]
    fn the_declarable_ops_catalogue_is_in_no_scope_table() {
        // `/vcs/declarable-ops` is `/github/declarable-ops`'s git twin, in no table for the same
        // reason: compiled constants, no project id, no database, no use to a scoped key that
        // cannot reach a single one of the routes this catalogue explains.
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
    /// Nine routes, all out of every table, and the reads are the half worth arguing for. A
    /// workflow is the *instructions an agent is given*: which nodes run, on which model, behind
    /// which gate. A run able to read the graph it is being executed by is a run reading the shape
    /// of its own supervision, and one able to write it could switch the review node off. The
    /// library listing goes with them — it names every workflow on the machine, which is a map of
    /// the house rather than a fact about this project.
    ///
    /// Membership rather than a request, like the commands above: `permits` is default-deny, so
    /// these are safe today by being nowhere. What that does not survive is somebody filing the
    /// GETs beside the eight `/projects/{id}/…` reads that share their prefix.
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
            // The editor's doors (spec 2026-11-25): each reads or writes a project's own copy of a
            // workflow, which governs what an agent does, so none of them is for a scoped key.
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
            // Reads a path nobody has vouched for — see `detect.rs`. Default-deny leaves it to the
            // key of the person sitting at the machine, which is the only one that should be able
            // to point this daemon at an arbitrary folder.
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

        // And the one that would matter most, asked as a request: ejecting writes a whole bundle
        // into the project's folder, which is exactly what §7.5 says may not have a door here that
        // an agent lacks.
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

    /// A department's key lives for hours and crosses dozens of subprocesses, which makes it the
    /// longest-lived key in the house and the one that most needs the death rule.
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

    /// Four credential families now share one `resolve`, and the prefix is all that separates them.
    /// A secret from one family presented under another's shape must authenticate nothing.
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
            // And each of the other three worn as the team's.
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

        // And the real one still does, so the loop above is refusing forgeries rather than
        // everything.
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

    /// The scope names the caller, and that is the property `web.rs` leans on for #15a. Asserted
    /// here because it is the thing that distinguishes this scope from `Service`, and the
    /// distinction is the whole argument for adding a fourth family rather than a fifth service.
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

    /// Every family the daemon mints now carries `nos_<kind>_`, in the secret half, with the
    /// lookup structure in front of it exactly as it was — and the redactor recognises each one
    /// without help, including the run and service keys that used to be a bare `<id>.<secret>`.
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

    /// Backward compatibility, the hard constraint of the prefix: a key minted before it — a bare
    /// 32-alphanumeric secret stored, and presented in the old shape — must still resolve to the
    /// scope it always did, for every family. Nothing was migrated, so nothing may stop working.
    #[tokio::test]
    async fn keys_minted_before_the_prefix_still_resolve() {
        let bare = "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6";
        assert_eq!(bare.len(), 32);

        // The control token, as an older daemon stored it.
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

        // An API key somebody pasted into a script months ago.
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

        // A team run still working when the daemon was upgraded.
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

        // A sidecar's key, from the row an older daemon left behind.
        sqlx::query("INSERT OR REPLACE INTO service_tokens (name, token) VALUES ('email', ?)")
            .bind(bare)
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            resolve(&state, &format!("email.{bare}")).await,
            Some(Scope::Service(Service::Email))
        );

        // A conversation's key, held by a CLI spawned before the upgrade.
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

        // And the prefix is no master key: a bare row does not answer to the marker glued on.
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

    /// After the launching turn's `result`, the kept process is still there and so is its task: the
    /// task's tool calls present the conversation's key and must be attributed to the launcher.
    /// Every test below uses a chat id of its own, because the process registry is process-wide.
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
    /// worktrees, so it is the owner's alone. Membership rather than a request, like
    /// the `/settings` routes above: `permits` is default-deny, so it is safe today by being in
    /// no table, and this is the test that says no to filing it beside the `/projects/{id}/...` reads.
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

    // ---- The chat-browser door (owner decision of 2026-10-15) -------------------------------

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

    // ---- The browser-agents door (plan browser-agent-linked, D2) ----------------------------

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

        // While the turn runs, its key is admitted: the refusals below are about the turn, not
        // about a door that is shut for everyone.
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
        // Between turns a `chat:` key can still resolve to a background task's launcher; that
        // run is no longer running, so the door itself refuses it whatever `resolve` returned.
        assert!(
            !chat_browser_agent_admits(&pool, &key, &Scope::Run(turn)).await,
            "a run that is not running is not a chat turn"
        );
    }

    // ---- messaging channel keys (D.15.1, §7.3) ------------------------------------------------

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
