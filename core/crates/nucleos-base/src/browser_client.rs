//! §spec pilar-de-browser
//!
//! Typed HTTP client for the browser sidecar's loopback API.
//!
//! Like `web_client.rs`, this keeps `browser.rs` from learning that the sidecar speaks HTTP. The
//! sidecar holds the owner's logged-in profiles, so every call carries the daemon token and goes to
//! loopback; no configuration points it anywhere else.
//!
//! # The one thing this module must not turn into an error
//!
//! A fence refusal arrives as HTTP 200 with `outcome: "refused"`, and stays a value all the way up.
//! Mapping it to an error would make it indistinguishable from a crashed browser, and the agent's
//! natural response to a crash (retry) is the one thing it must not do with a refusal.
//!
//! # Why the placement is built here and not there
//!
//! The sidecar refuses an `/open` that does not name its profile: a wrong guess either loses the
//! person's logins or hands them to a stranger's page. So `Placement` is a required argument,
//! produced from `browser_policy::decide`, with no constructor that fills in a default.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Which profile a session runs in. The wire form of `browser_policy::Profile`, kept apart from it
/// because one is a decision and the other is a directory on another process's disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRef {
    /// `"project"` or `"ephemeral"` — `browser_policy::Profile::as_str`.
    pub kind: String,
    /// The project id or the run id. The sidecar turns this into a directory name and validates it
    /// there; it is lowercased on the way out because the sidecar refuses uppercase, which it does
    /// because Windows would fold `Acme` and `acme` into one profile holding one set of cookies.
    pub id: String,
}

/// Where a session runs, and what it may load: the núcleo's decision, travelling as one value.
///
/// The two fields are one decision: a profile without its site list holds logins with no rule about
/// where they may be sent; a site list without its profile is a rule nothing enforces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub profile: ProfileRef,
    /// Empty for an ephemeral profile, and it must be: there are no logins in it to protect, and the
    /// sidecar's fence refuses a list it would have to ignore rather than accepting a security
    /// control that does nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<String>,
    /// Which of those origins this profile may also SUBMIT A FORM to.
    ///
    /// A separate list, not a flag on the first: reading a site and acting as the person on it are
    /// different permissions (read the Jira, open no tickets). A person grants it separately.
    ///
    /// Empty for an ephemeral profile: a throwaway has no login for a form to be submitted AS.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable: Vec<String>,
    /// Loopback origins (`http://localhost:5173`) the owner allowed this project's agent to open.
    /// Empty for no project. The sidecar's fence refuses the machine's own address otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_origins: Vec<String>,
    /// Ports on this machine the agent may never reach, whatever `local_origins` says: the daemon's
    /// HTTP port, every sidecar port and the shell's CDP ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden_ports: Vec<u16>,
}

impl Placement {
    /// The same placement, carrying the project's allowed loopback origins (set by the núcleo).
    pub fn with_local_origins(mut self, local_origins: Vec<String>) -> Self {
        self.local_origins = local_origins;
        self
    }

    /// The same placement, carrying the ports that stay forbidden.
    pub fn with_forbidden_ports(mut self, forbidden_ports: Vec<u16>) -> Self {
        self.forbidden_ports = forbidden_ports;
        self
    }

    /// The placement for a project profile and the sites it admits, none of which it may write to.
    ///
    /// Read-only by default; a caller that means otherwise says so with [`Placement::writing_to`].
    /// A constructor defaulting to writing would put the permission behind someone remembering to
    /// pass an empty vector.
    pub fn project(project_id: &str, origins: Vec<String>) -> Self {
        Self {
            profile: ProfileRef {
                kind: crate::browser_policy::Profile::Project.as_str().to_string(),
                id: slug(project_id),
            },
            origins,
            writable: Vec::new(),
            local_origins: Vec::new(),
            forbidden_ports: Vec::new(),
        }
    }

    /// The same placement, naming which of its origins may be submitted to.
    pub fn writing_to(mut self, writable: Vec<String>) -> Self {
        self.writable = writable;
        self
    }

    /// The placement for a throwaway. No origin list, by construction rather than by discipline.
    pub fn ephemeral(run_id: &str) -> Self {
        Self {
            profile: ProfileRef {
                kind: crate::browser_policy::Profile::Ephemeral
                    .as_str()
                    .to_string(),
                id: slug(run_id),
            },
            origins: Vec::new(),
            writable: Vec::new(),
            local_origins: Vec::new(),
            forbidden_ports: Vec::new(),
        }
    }
}

/// Reduce an id to what the sidecar accepts as a directory name: lowercase, and `[a-z0-9_-]`.
///
/// The sidecar validates this again; this is not a substitute for that check and must not become
/// one. It only keeps an ordinary id (numeric, uuid) from failing over a capital letter, while
/// anything genuinely strange still arrives for the far side to reject.
fn slug(id: &str) -> String {
    id.to_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-' {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Why the fence stopped something. A closed vocabulary, mirroring the sidecar's — the núcleo has to
/// tell these apart without reading prose.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Refusal {
    pub consequence: String,
    #[serde(default)]
    pub detail: String,
    /// What the agent can do about it: `snapshot`, `goto`, `handoff` or `none`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub next: String,
    /// The origin the refusal is about, when the sidecar names one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
}

/// The reply of `/owner/attach`: the session (driven through the ordinary session routes) and the
/// registrable domain (eTLD+1) of the tab at attach time.
#[derive(Debug, Clone, Deserialize)]
pub struct OwnerAttached {
    pub session: Session,
    #[serde(default)]
    pub site: String,
}

/// One cross-site top-level navigation the owner-tab fence is holding (`/owner/navigations`).
#[derive(Debug, Clone, Deserialize)]
pub struct SuspendedNavigation {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    pub url: String,
    #[serde(default)]
    pub site: String,
}

/// Whether an attach failure is the sidecar's 409 `tab_busy` (the tab already has a lease there);
/// the one place that knows how that refusal is spelled in the `Failed` text.
pub fn is_tab_busy(error: &BrowserError) -> bool {
    matches!(error, BrowserError::Failed(why) if why.starts_with("409") && why.contains("tab_busy"))
}

/// One browsing session.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Session {
    pub id: String,
    pub mode: String,
    pub requested_url: String,
    /// Where it actually landed. Separate from `requested_url` because the profile decision is a
    /// conjunction over the two, and a redirect is exactly the case the allowlist exists for.
    pub final_url: String,
    #[serde(default)]
    pub title: String,
    /// Non-null when the fence stopped the navigation this session was opened for. The session
    /// exists and is addressable; it is simply empty.
    #[serde(default)]
    pub refusal: Option<Refusal>,
    /// The page had not finished arriving: opening waits, bounded, and this says the bound was
    /// reached. It separates an empty page from one that has not got there yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub still_loading: bool,
    /// The HTTP status the page came back with, and 0 when nothing said.
    ///
    /// A 404 renders like any page, so an agent would conclude the thing is not there when the
    /// request failed. 0 means nothing said (a back-forward cache document produces no response),
    /// never "fine".
    #[serde(default, skip_serializing_if = "is_zero")]
    pub status: i64,
    /// The open was refused and the sidecar already closed the session: the id names nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
}

/// The sidecar's answer to `/embedded/prepare`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EmbeddedPrepared {
    /// `host:port` of the project's fence proxy on loopback.
    pub proxy_addr: String,
}

/// One thing on the page the agent may refer to.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Element {
    /// A handle minted by the driver ("e5"), never a CSS selector: a ref can only name something a
    /// snapshot actually showed.
    ///
    /// Defaulted because prose has none: `role: "text"` entries arrive without a ref, and requiring
    /// one would fail to decode the whole snapshot.
    #[serde(rename = "ref", default, skip_serializing_if = "String::is_empty")]
    pub element_ref: String,
    pub role: String,
    pub name: String,
    /// What is IN it — the characters in a textbox, the number on a slider. Without it an agent that
    /// types cannot read back what it typed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    /// The accessibility properties that change what an act would MEAN: `checked`/`unchecked`,
    /// `disabled`, `expanded`/`collapsed`, `selected`, `required`, `focused`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state: Vec<String>,
    /// Where a link goes: a path for the page's own origin, the whole address otherwise. Without it
    /// two links called "Details" are indistinguishable, and `goto` has no address to use.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

/// One kind of thing on the page that the accessibility tree does not carry.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Unread {
    pub kind: String,
    pub count: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Snapshot {
    pub session_id: String,
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub elements: Vec<Element>,
    /// The page continues past the last element here (the text budget ran out). An agent that
    /// cannot tell a short page from a cut-off one concludes the rest does not exist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Where the prose stopped, to be passed back as `text_from` to read on. Present only when
    /// `truncated` is, so its presence is the offer.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub text_next: i64,
    /// The same offer for the actionable elements, which have a budget of their own.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub controls_next: i64,
    /// What the page tried to do for itself and the fence stopped, since this document loaded.
    ///
    /// The injected CSP is enforced inside the renderer: no request is made, so interception has
    /// nothing to report. This stops the agent concluding a page that rendered a shell is blank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Blocked>,
    /// What is ON the page that the accessibility tree cannot express: a canvas, a video, an
    /// undescribed drawing or image.
    ///
    /// A canvas page (chart, map, PDF viewer) leaves nothing in the tree. This does not make the
    /// drawing readable; it makes the absence legible, so the agent asks a person instead of
    /// concluding the answer is not there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<Unread>,
    /// The page had not finished arriving when this reading was taken.
    ///
    /// Carried here so the flag can be lowered: another reading is all an agent can do about it.
    /// There is no `wait` verb on purpose.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub still_loading: bool,
    /// Questions the page put to a PERSON, and the answers it was given instead.
    ///
    /// `alert`, `confirm`, `prompt` and `beforeunload` freeze the renderer until the debugger
    /// answers; the sidecar answers no, since accepting would decide on somebody's behalf on a
    /// page-controlled surface. Reported so the agent does not conclude its click was broken.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dialogs: Vec<Dialog>,
    /// The HTTP status of the page being read, 0 when nothing said. Same meaning as on `Session`;
    /// here because a click or goto replaces the document without a new session.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub status: i64,
    /// A layer covering the page, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<Overlay>,
}

/// The layer covering the page: the refs of the controls inside it, buttons first. Empty when none
/// of them could be read.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Overlay {
    #[serde(default)]
    pub refs: Vec<String>,
}

/// One question the page asked a person, and the answer given on their behalf.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dialog {
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    pub answer: String,
}

/// What the injected CSP stopped: how many, and the most recent one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blocked {
    pub count: i64,
    pub consequence: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// The answer to an action: done, or refused with a named consequence.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ActResult {
    pub outcome: String,
    #[serde(default)]
    pub refusal: Option<Refusal>,
    /// The act replaced the document, so every ref from before it names something that is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub navigated: bool,
    /// Where the page ended up, filled only when the act moved it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// The page it moved to had not finished arriving. Same meaning as on [`Session`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub still_loading: bool,
    /// The form submissions this act actually SENT — the ones the fence let through.
    ///
    /// Only what left: a submission the fence stopped is a refusal, not a write.
    /// `browser::post_act` files these in `browser_writes` before answering the caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<Write>,
    /// Whether the gesture reached the page: `no`, `yes` or `unknown`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub performed: String,
    /// What the fence stopped around this act, whatever the outcome.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stopped: Vec<Stopped>,
    /// Questions the page asked while the act ran, answered automatically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dialogs: Vec<Dialog>,
    /// On a `type` or `select` that was done: whether the field holds what was asked. The value
    /// itself is never sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_matches: Option<bool>,
}

/// One thing the fence stopped around an act.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Stopped {
    pub consequence: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
    /// `scheme://host[:port]/path`, without query or fragment.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// `during` this act, or left over from the `previous-act`.
    #[serde(default)]
    pub attribution: String,
}

/// One annotated picture of a page: what a person would see, with the agent's own refs drawn on it.
///
/// The labels ARE the refs. Nothing here is a coordinate, and no verb takes one (see the sidecar's
/// `browser.LookResult`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LookResult {
    /// The picture, base64, as it arrived. Never decoded on this side: it is passed to the model as
    /// an image block, and decoding it here would only be re-encoding it a line later.
    pub image: String,
    pub mime: String,
    /// The refs actually drawn, which is fewer than the session knows: what is scrolled out of the
    /// viewport gets no label.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default)]
    pub width: i64,
    #[serde(default)]
    pub height: i64,
}

/// One form submission that left this machine, as much of it as is safe to keep.
///
/// The names of the fields and how many there were. Never the values (see the sidecar's
/// `browser.Write`): a form carries passwords, tokens and private text, and recording them would
/// make this database the resting place of every credential an agent types.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Write {
    /// Where it went, in the shape `browser_sites.origin` is written in — so the join a person makes
    /// by eye is the join the database would make.
    pub origin: String,
    /// The form's action with its query removed, and the method it went with.
    pub action: String,
    pub method: String,
    /// The NAMES of the fields submitted, in document order, and the true total: a long form's list
    /// is truncated while the count stays true.
    #[serde(default)]
    pub fields: Vec<String>,
    #[serde(default)]
    pub field_count: i64,
    /// The act that caused it: the ref from the snapshot and the verb.
    #[serde(default)]
    pub r#ref: String,
    #[serde(default)]
    pub verb: String,
    /// The NAMES of any files this submission carried, never their contents: `fields`' argument
    /// concentrated, since a file is the densest thing an agent can send.
    #[serde(default)]
    pub files: Vec<String>,
}

impl ActResult {
    pub fn refused(&self) -> bool {
        self.outcome == "refused"
    }
}

/// The driver's half of asking for the wheel: the session is ready to be shown to a person.
///
/// It does not hand anything over: the request lives in `proposals.rs` because the daemon runs
/// without a shell. This marks the sidecar so the agent's actions are refused rather than queued.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HandoffTicket {
    pub session_id: String,
    pub mode: String,
    pub url: String,
    #[serde(default)]
    pub reason: String,
}

/// The window, open, with a person in front of it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Wheel {
    pub session: String,
    pub mode: String,
    pub url: String,
    /// The agent sessions closed to make room: one browser per profile, so a handover takes down
    /// an existing one, and its rows must be closed or the UI offers a browser that is gone.
    #[serde(default)]
    pub displaced: Vec<String>,
}

/// The wheel coming back, carrying the only thing that makes the trip worth recording.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Returned {
    /// The navigation the headful window recorded. Candidates, not permissions: nothing is granted
    /// until a person says so.
    #[serde(default)]
    pub chain: Vec<String>,
}

/// A sidecar answer handed on untouched: its status and its body bytes.
#[derive(Debug, Clone)]
pub struct Relayed {
    pub status: u16,
    pub body: Vec<u8>,
}

/// What went wrong, in the shapes a caller has to tell apart.
#[derive(Debug)]
pub enum BrowserError {
    /// The sidecar is not running or not answering.
    Unreachable(String),
    /// The fence is not attached, so the sidecar refuses to browse. Separate from
    /// [`BrowserError::Failed`]: report why browsing is unavailable, never retry until it works.
    FenceDown(String),
    /// No such session — it was closed, or the sidecar restarted and took every session with it.
    NoSuchSession(String),
    /// The request was malformed. In practice this means a placement the sidecar would not accept,
    /// which is a bug on this side rather than anything the person can act on.
    BadRequest(String),
    /// The driver does not support it.
    Unsupported(String),
    /// Anything else.
    Failed(String),
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BrowserError::Unreachable(why) => write!(f, "browser sidecar unreachable: {why}"),
            BrowserError::FenceDown(why) => write!(f, "browsing is fenced off: {why}"),
            BrowserError::NoSuchSession(why) => write!(f, "no such browsing session: {why}"),
            BrowserError::BadRequest(why) => {
                write!(f, "the browser sidecar refused the request: {why}")
            }
            BrowserError::Unsupported(why) => {
                write!(f, "unsupported by this browser driver: {why}")
            }
            BrowserError::Failed(why) => write!(f, "browser request failed: {why}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrowserClient {
    http: reqwest::Client,
    /// For the live view's long-lived stream: a connect timeout and no total one, because a stream
    /// that lasts as long as the session would be cut by `CALL_TIMEOUT`.
    stream_http: reqwest::Client,
    base: String,
    token: String,
}

/// The ceiling on one sidecar call. Above the sidecar's own open timeout (30s by default) so a
/// navigation timing out over there returns a legible error; racing timeouts name the wrong side.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);

impl BrowserClient {
    pub fn new(addr: &str, token: String) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(CALL_TIMEOUT)
                .build()
                .unwrap_or_default(),
            stream_http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
            base: format!("http://{addr}"),
            token,
        }
    }

    pub async fn open(&self, url: &str, placement: &Placement) -> Result<Session, BrowserError> {
        self.open_placed(url, placement, false).await
    }

    /// Opens a window the person can see. The sidecar reads `visible` INSIDE `placement`, so it goes
    /// there and never as a top-level field (which would marshal fine and arrive nowhere).
    pub async fn open_visible(
        &self,
        url: &str,
        placement: &Placement,
    ) -> Result<Session, BrowserError> {
        self.open_placed(url, placement, true).await
    }

    async fn open_placed(
        &self,
        url: &str,
        placement: &Placement,
        visible: bool,
    ) -> Result<Session, BrowserError> {
        let mut placement = serde_json::to_value(placement)
            .map_err(|error| BrowserError::Failed(error.to_string()))?;
        if visible && let Some(object) = placement.as_object_mut() {
            object.insert("visible".into(), serde_json::Value::Bool(true));
        }
        self.call(
            "/open",
            &serde_json::json!({ "url": url, "placement": placement }),
        )
        .await
    }

    /// Pushes one message into the chat panel of a visible session.
    pub async fn panel_push(
        &self,
        session: &str,
        message: &serde_json::Value,
    ) -> Result<(), BrowserError> {
        let response = self
            .post(
                "/panel/push",
                &serde_json::json!({ "session": session, "message": message }),
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    /// Opens the panel's event stream for a session; handed back unread, like `watch`.
    pub async fn panel_events(&self, session: &str) -> Result<reqwest::Response, BrowserError> {
        let response = self
            .stream_http
            .post(format!("{}/panel/events", self.base))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "session": session }))
            .send()
            .await
            .map_err(|error| BrowserError::Unreachable(error.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        Err(self.read_error(status, response).await)
    }

    /// Read the page. `changes_only` asks for what moved since the previous snapshot. `text_from`
    /// resumes prose where a truncated snapshot stopped. `find` keeps only the lines that say it.
    pub async fn snapshot(
        &self,
        session_id: &str,
        changes_only: bool,
        text_from: i64,
        controls_from: i64,
        find: &str,
    ) -> Result<Snapshot, BrowserError> {
        self.call(
            "/snapshot",
            &serde_json::json!({
                "session_id": session_id,
                "changes_only": changes_only,
                "text_from": text_from,
                "controls_from": controls_from,
                "find": find,
            }),
        )
        .await
    }

    pub async fn act(
        &self,
        session_id: &str,
        kind: &str,
        element_ref: &str,
        text: &str,
        filename: &str,
    ) -> Result<ActResult, BrowserError> {
        self.call(
            "/act",
            &serde_json::json!({
                "session_id": session_id,
                "kind": kind,
                "ref": element_ref,
                "text": text,
                // Only upload reads it; it travels on every act so the shape does not vary by verb.
                "filename": filename,
            }),
        )
        .await
    }

    /// The annotated picture, for the AGENT to look at.
    ///
    /// JSON and not bytes, unlike [`BrowserClient::screenshot`], because the labels travel with the
    /// picture; refs in a header would split one answer across two places.
    pub async fn look(&self, session_id: &str) -> Result<LookResult, BrowserError> {
        self.call("/look", &serde_json::json!({ "session_id": session_id }))
            .await
    }

    /// Pixels, for a person to look at. Returns PNG bytes rather than JSON, which is why it does not
    /// go through [`BrowserClient::call`].
    pub async fn screenshot(&self, session_id: &str) -> Result<Vec<u8>, BrowserError> {
        let response = self
            .post(
                "/screenshot",
                &serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.read_error(status, response).await);
        }
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| BrowserError::Failed(error.to_string()))
    }

    pub async fn handoff(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<HandoffTicket, BrowserError> {
        self.call(
            "/handoff",
            &serde_json::json!({ "session_id": session_id, "reason": reason }),
        )
        .await
    }

    /// Hand the wheel to a person: close the agent's browser, open a headful one over the project's
    /// profile.
    ///
    /// The placement is sent rather than inferred from the session: the handover profile is not the
    /// one the agent was in. A run that hit a login wall was almost certainly in a throwaway, which
    /// is deleted with the run, so logging in there would be logging into something about to be
    /// erased.
    pub async fn take_wheel(
        &self,
        session_id: &str,
        url: &str,
        placement: &Placement,
    ) -> Result<Wheel, BrowserError> {
        self.call(
            "/wheel/take",
            &serde_json::json!({
                "session_id": session_id,
                "url": url,
                "placement": placement,
            }),
        )
        .await
    }

    /// Take the wheel back: close the person's window and read what it recorded.
    pub async fn return_wheel(&self, session_id: &str) -> Result<Returned, BrowserError> {
        self.call(
            "/wheel/return",
            &serde_json::json!({ "session_id": session_id }),
        )
        .await
    }

    /// Start a person-driven stretch on a session (the shell seat). Any 2xx is success; the sidecar's
    /// refusal comes back as the usual classified error.
    pub async fn begin_person(&self, session: &str) -> Result<(), BrowserError> {
        let response = self
            .post("/person/begin", &serde_json::json!({ "session": session }))
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    /// End a person-driven stretch and read the navigation chain it recorded.
    pub async fn end_person(&self, session: &str) -> Result<Returned, BrowserError> {
        self.call("/person/end", &serde_json::json!({ "session": session }))
            .await
    }

    /// Forward a batch of input events. The sidecar's status and body are relayed verbatim; `Err` only
    /// when the sidecar is unreachable. The seat nonce is checked by the caller and never sent here.
    pub async fn person_input(
        &self,
        session: &str,
        events: &serde_json::Value,
    ) -> Result<Relayed, BrowserError> {
        self.relay(
            "/input",
            &serde_json::json!({ "session": session, "events": events }),
        )
        .await
    }

    /// Answer a page prompt (dialog, permission). Relayed verbatim, like [`Self::person_input`].
    pub async fn answer(
        &self,
        session: &str,
        prompt: &str,
        answer: &serde_json::Value,
    ) -> Result<Relayed, BrowserError> {
        self.relay(
            "/answer",
            &serde_json::json!({ "session": session, "prompt": prompt, "answer": answer }),
        )
        .await
    }

    async fn relay(&self, path: &str, body: &serde_json::Value) -> Result<Relayed, BrowserError> {
        let response = self.post(path, body).await?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .map_err(|error| BrowserError::Unreachable(error.to_string()))?
            .to_vec();
        Ok(Relayed { status, body })
    }

    /// Delete a project's profile from disk ("Esquecer").
    ///
    /// The one call that destroys something a person made; it takes a whole [`Placement`] rather
    /// than a project id so the profile name is built in one place only.
    pub async fn forget(&self, placement: &Placement) -> Result<Vec<String>, BrowserError> {
        #[derive(Deserialize)]
        struct Stopped {
            #[serde(default)]
            stopped: Vec<String>,
        }
        let answer: Stopped = self
            .call(
                "/forget",
                &serde_json::json!({ "profile": placement.profile }),
            )
            .await?;
        Ok(answer.stopped)
    }

    pub async fn close(&self, session_id: &str) -> Result<(), BrowserError> {
        let response = self
            .post("/close", &serde_json::json!({ "session_id": session_id }))
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    /// Asks the sidecar for the fence proxy of an embedded project (one per project, idempotent).
    /// The agent's browser environment is built with `--proxy-server=<proxy_addr>`.
    pub async fn embedded_prepare(
        &self,
        project: &str,
        placement: &Placement,
    ) -> Result<EmbeddedPrepared, BrowserError> {
        self.call(
            "/embedded/prepare",
            &serde_json::json!({ "project": project, "placement": placement }),
        )
        .await
    }

    /// Attaches to the agent tab the shell opened at `about:blank#<nonce>` in the embedded browser
    /// reachable at `cdp_http`, then navigates it to `url`. The reply is the same wire type as `/open`.
    pub async fn embedded_attach(
        &self,
        project: &str,
        cdp_http: &str,
        nonce: &str,
        url: &str,
        placement: &Placement,
    ) -> Result<Session, BrowserError> {
        self.call(
            "/embedded/attach",
            &serde_json::json!({
                "project": project,
                "cdp_http": cdp_http,
                "nonce": nonce,
                "url": url,
                "placement": placement,
            }),
        )
        .await
    }

    /// Drops the project's fence proxy and CDP connection (204).
    pub async fn embedded_forget(&self, project: &str) -> Result<(), BrowserError> {
        let response = self
            .post(
                "/embedded/forget",
                &serde_json::json!({ "project": project }),
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    /// Detaches an embedded session from its host window without closing it (204).
    pub async fn embedded_detach(&self, session_id: &str) -> Result<(), BrowserError> {
        let response = self
            .post(
                "/embedded/detach",
                &serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    /// Reattaches a previously detached embedded session to its host window. Answers the sites
    /// visited while detached (empty when it was not detached).
    pub async fn embedded_reattach(&self, session_id: &str) -> Result<Vec<String>, BrowserError> {
        #[derive(serde::Deserialize)]
        struct Reattached {
            #[serde(default)]
            chain: Vec<String>,
        }
        let reattached: Reattached = self
            .call(
                "/embedded/reattach",
                &serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        Ok(reattached.chain)
    }

    /// Attaches to one of the OWNER's own tabs, by its CDP `target_id`, in the owner browser
    /// reachable at `cdp_http` (`POST /owner/attach`). The sidecar checks the id against that
    /// browser's `/json/list`: an id it does not list, or one that is not a page, answers 404 and
    /// arrives here as `NoSuchSession`. A tab another lease already holds answers 409
    /// `{"error":"tab_busy"}`, which [`is_tab_busy`] recognizes in the `Failed` text.
    pub async fn owner_attach(
        &self,
        cdp_http: &str,
        target_id: &str,
    ) -> Result<OwnerAttached, BrowserError> {
        self.call(
            "/owner/attach",
            &serde_json::json!({ "cdp_http": cdp_http, "target_id": target_id }),
        )
        .await
    }

    /// Lets go of an owner-tab session without closing the tab (204).
    pub async fn owner_detach(&self, session_id: &str) -> Result<(), BrowserError> {
        let response = self
            .post(
                "/owner/detach",
                &serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    /// The cross-site navigations the fence suspended since the last call (`POST /owner/navigations`).
    /// `wait_ms` 0 answers at once; each navigation is returned once.
    pub async fn owner_navigations(
        &self,
        session_id: &str,
        wait_ms: u64,
    ) -> Result<Vec<SuspendedNavigation>, BrowserError> {
        self.call(
            "/owner/navigations",
            &serde_json::json!({ "session_id": session_id, "wait_ms": wait_ms }),
        )
        .await
    }

    /// The owner's verdict on one suspended navigation (204). An unknown or expired id answers 404,
    /// which arrives as `NoSuchSession`.
    pub async fn owner_answer(
        &self,
        session_id: &str,
        navigation_id: &str,
        allow: bool,
    ) -> Result<(), BrowserError> {
        self.post_no_content(
            "/owner/navigation/answer",
            &serde_json::json!({ "session_id": session_id, "id": navigation_id, "allow": allow }),
        )
        .await
    }

    /// Extends the lease's authorized site set (204).
    pub async fn owner_sites(
        &self,
        session_id: &str,
        sites: &[String],
    ) -> Result<(), BrowserError> {
        self.post_no_content(
            "/owner/sites",
            &serde_json::json!({ "session_id": session_id, "sites": sites }),
        )
        .await
    }

    async fn post_no_content(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(), BrowserError> {
        let response = self.post(path, body).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(self.read_error(status, response).await)
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, BrowserError> {
        let response = self.post(path, body).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.read_error(status, response).await);
        }
        response
            .json::<T>()
            .await
            .map_err(|error| BrowserError::Failed(error.to_string()))
    }

    /// Opens the sidecar's record stream for a session. The response is handed back unread: the
    /// caller pumps it, and dropping it closes the request.
    pub async fn watch(&self, session: &str) -> Result<reqwest::Response, BrowserError> {
        let response = self
            .stream_http
            .post(format!("{}/watch", self.base))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "session_id": session }))
            .send()
            .await
            .map_err(|error| BrowserError::Unreachable(error.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        Err(self.read_error(status, response).await)
    }

    async fn post(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, BrowserError> {
        self.http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|error| BrowserError::Unreachable(error.to_string()))
    }

    async fn read_error(
        &self,
        status: reqwest::StatusCode,
        response: reqwest::Response,
    ) -> BrowserError {
        let body = response.text().await.unwrap_or_default();
        classify(status.as_u16(), body.trim())
    }
}

/// Turn the sidecar's status code into the variant a caller can act on.
///
/// Pure, as in `web_client.rs`: the mapping that decides whether a caller may retry must be
/// testable without a live socket.
fn classify(status: u16, body: &str) -> BrowserError {
    let body = body.to_string();
    match status {
        400 => BrowserError::BadRequest(body),
        401 => BrowserError::Failed(format!("unauthorized: {body}")),
        404 => BrowserError::NoSuchSession(body),
        501 => BrowserError::Unsupported(body),
        503 => BrowserError::FenceDown(body),
        other => BrowserError::Failed(format!("{other}: {body}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_url_is_loopback_http() {
        let client = BrowserClient::new("127.0.0.1:8795", "t".into());
        assert_eq!(client.base, "http://127.0.0.1:8795");
    }

    /// A fence that is not attached must not look like a crash: a crash invites a retry, and what
    /// would be retried is browsing without a fence.
    #[test]
    fn a_fence_that_is_down_is_not_a_crash() {
        assert!(matches!(
            classify(503, "fence is not attached: refusing to browse"),
            BrowserError::FenceDown(_)
        ));
        assert!(matches!(
            classify(502, "open failed"),
            BrowserError::Failed(_)
        ));
    }

    /// An unknown session is its own case: open a new one, neither report a fault nor retry the id.
    #[test]
    fn a_lost_session_is_distinguishable_from_a_broken_sidecar() {
        assert!(matches!(
            classify(404, "no such session"),
            BrowserError::NoSuchSession(_)
        ));
        assert!(matches!(
            classify(400, "placement: profile: no kind"),
            BrowserError::BadRequest(_)
        ));
    }

    /// An unknown status keeps its number.
    #[test]
    fn an_unexpected_status_is_named_in_the_message() {
        assert!(classify(418, "teapot").to_string().contains("418"));
    }

    /// The wire shape must match the sidecar's (different language), so field names are asserted.
    /// A rename on either side is a placement that arrives empty, answered with 400.
    #[test]
    fn the_placement_serialises_the_way_the_sidecar_reads_it() {
        let placement = Placement::project("42", vec!["https://jira.example.org".into()]);
        let json = serde_json::to_value(&placement).expect("serialisable");
        assert_eq!(json["profile"]["kind"], "project");
        assert_eq!(json["profile"]["id"], "42");
        assert_eq!(json["origins"][0], "https://jira.example.org");
    }

    /// The two loopback fields use the names the sidecar reads, and are absent while empty.
    #[test]
    fn the_placement_carries_local_origins_and_forbidden_ports() {
        let placement = Placement::project("42", vec![])
            .with_local_origins(vec!["http://localhost:5173".into()])
            .with_forbidden_ports(vec![7000, 9222]);
        let json = serde_json::to_value(&placement).expect("serialisable");
        assert_eq!(json["local_origins"][0], "http://localhost:5173");
        assert_eq!(json["forbidden_ports"][1], 9222);
        let bare = serde_json::to_value(Placement::ephemeral("r1")).expect("serialisable");
        assert!(bare.get("local_origins").is_none() && bare.get("forbidden_ports").is_none());
    }

    /// An ephemeral placement carries no list at all, not an empty one or a null. The sidecar's
    /// fence refuses a list under the ephemeral rule, which makes a mix-up loud.
    #[test]
    fn an_ephemeral_placement_has_no_origins() {
        let placement = Placement::ephemeral("run-7");
        assert!(placement.origins.is_empty());
        let json = serde_json::to_value(&placement).expect("serialisable");
        assert!(json.get("origins").is_none(), "{json}");
        assert_eq!(json["profile"]["kind"], "ephemeral");
    }

    /// The sidecar refuses uppercase ids because Windows folds `Acme` and `acme` into one directory
    /// (one set of cookies for two identities); lowercasing keeps the ordinary case clear of that.
    #[test]
    fn an_id_is_reduced_to_what_a_directory_name_may_be() {
        assert_eq!(Placement::project("Acme", vec![]).profile.id, "acme");
        assert_eq!(Placement::ephemeral("../escape").profile.id, "---escape");
        assert_eq!(
            Placement::ephemeral("7f3a1c2e-9b4d-4a6f").profile.id,
            "7f3a1c2e-9b4d-4a6f"
        );
    }

    /// A refusal is a value on a 200, so it must survive a round trip as data rather than as an
    /// error. This is the shape `browser.rs` reads to decide what to tell the agent.
    #[test]
    fn act_result_keeps_the_new_fields() {
        let sent = serde_json::json!({
            "outcome": "refused",
            "performed": "yes",
            "refusal": {
                "consequence": "loopback",
                "detail": "d",
                "next": "snapshot",
                "origin": "http://localhost:3000"
            },
            "stopped": [{
                "consequence": "download",
                "method": "GET",
                "url": "https://example.com/a",
                "attribution": "previous-act"
            }],
            "dialogs": [{"kind": "confirm", "message": "sure?", "answer": "dismissed"}],
            "field_matches": false
        });
        let result: ActResult = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(serde_json::to_value(result).unwrap(), sent);

        let bare = serde_json::json!({"outcome": "done", "refusal": null});
        let result: ActResult = serde_json::from_value(bare.clone()).unwrap();
        assert_eq!(serde_json::to_value(result).unwrap(), bare);

        let closed = serde_json::json!({
            "id": "s1",
            "mode": "agent",
            "requested_url": "https://example.com/",
            "final_url": "https://example.com/",
            "title": "",
            "refusal": null,
            "closed": true
        });
        let session: Session = serde_json::from_value(closed.clone()).unwrap();
        assert!(session.closed);
        assert_eq!(serde_json::to_value(session).unwrap(), closed);
    }

    #[test]
    fn snapshot_keeps_the_overlay() {
        let sent = serde_json::json!({
            "session_id": "s1",
            "url": "https://example.com/",
            "title": "",
            "elements": [],
            "overlay": {"refs": ["e3", "e4"]}
        });
        let snapshot: Snapshot = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(serde_json::to_value(snapshot).unwrap(), sent);
    }

    #[test]
    fn a_refusal_arrives_as_a_value() {
        let result: ActResult = serde_json::from_str(
            r#"{"outcome":"refused","refusal":{"consequence":"form-submission","detail":"POST /orders"}}"#,
        )
        .expect("a refusal is a value");
        assert!(result.refused());
        assert_eq!(
            result.refusal.expect("named").consequence,
            "form-submission"
        );

        let done: ActResult = serde_json::from_str(r#"{"outcome":"done"}"#).expect("done");
        assert!(!done.refused());
        assert!(done.refusal.is_none());
    }

    /// An act that moved the page says so, and says where to.
    ///
    /// The fields are absent on the ordinary act, so a struct that dropped them would decode every
    /// payload happily and leave the agent holding refs into a gone document.
    #[test]
    fn an_act_that_navigated_carries_where_it_went() {
        let result: ActResult = serde_json::from_str(
            r#"{"outcome":"done","navigated":true,"url":"https://example.org/next","still_loading":true}"#,
        )
        .expect("a navigation is a value");
        assert!(result.navigated);
        assert_eq!(result.url, "https://example.org/next");
        assert!(result.still_loading);

        let ordinary: ActResult = serde_json::from_str(r#"{"outcome":"done"}"#).expect("done");
        assert!(
            !ordinary.navigated,
            "a click that changed nothing must not claim otherwise"
        );
        assert!(ordinary.url.is_empty());
    }

    /// A cut snapshot offers a way to read on, and a whole one offers none.
    ///
    /// The presence of the offset IS the offer; a default zero on a complete page would send the
    /// agent back to reread it.
    #[test]
    fn a_cut_snapshot_says_where_to_read_on_from() {
        let cut: Snapshot = serde_json::from_str(
            r#"{"session_id":"s1","url":"https://example.org/","truncated":true,"text_next":20000}"#,
        )
        .expect("a truncated snapshot");
        assert!(cut.truncated);
        assert_eq!(cut.text_next, 20000);

        let whole: Snapshot =
            serde_json::from_str(r#"{"session_id":"s1","url":"https://example.org/"}"#)
                .expect("a whole snapshot");
        assert!(!whole.truncated);
        assert_eq!(whole.text_next, 0);
    }

    /// A page the fence left able to render nothing says so on the reading.
    ///
    /// Absent on the ordinary page, so the field must survive both ways: defaulting it to a zero
    /// count would report every page as fine.
    #[test]
    fn a_page_the_fence_left_empty_says_so() {
        let shell: Snapshot = serde_json::from_str(
            r#"{"session_id":"s1","url":"https://example.org/","blocked":{"count":3,"consequence":"page-request","detail":"the page tried to reach https://example.org/content on its own"}}"#,
        )
        .expect("a blocked reading");
        let blocked = shell.blocked.expect("carried");
        assert_eq!(blocked.count, 3);
        assert_eq!(blocked.consequence, "page-request");
        assert!(blocked.detail.contains("/content"));

        let ordinary: Snapshot =
            serde_json::from_str(r#"{"session_id":"s1","url":"https://example.org/"}"#)
                .expect("an ordinary reading");
        assert!(
            ordinary.blocked.is_none(),
            "a page nothing was refused on must not look refused"
        );
    }

    /// A sidecar that answers the driver's routes the way the Go one does, so the client can be
    /// driven over a real socket instead of only being reasoned about.
    ///
    /// It records what ARRIVED: the failure mode is a field serialised under a name the far side
    /// does not read, a 400 in production and invisible to a test that only checks the reply.
    async fn stub_sidecar() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::extract::Path;
        use axum::response::IntoResponse as _;
        use axum::routing::post;

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().route(
            "/{verb}",
            post(
                move |Path(verb): Path<String>,
                      headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorder = recorder.clone();
                    async move {
                        let authorization = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        recorder.lock().unwrap().push(serde_json::json!({
                            "verb": verb,
                            "authorization": authorization,
                            "body": body,
                        }));
                        match verb.as_str() {
                            "open" => axum::Json(serde_json::json!({
                                "id": "s1", "mode": "agent",
                                "requested_url": "https://jira.example.org/",
                                "final_url": "https://jira.example.org/browse",
                                "title": "Jira",
                            }))
                            .into_response(),
                            "snapshot" => axum::Json(serde_json::json!({
                                "session_id": "s1", "url": "https://jira.example.org/", "title": "Jira",
                                "elements": [{"ref": "e5", "role": "button", "name": "Sign in"}],
                            }))
                            .into_response(),
                            "act" => axum::Json(serde_json::json!({
                                "outcome": "refused",
                                "refusal": {"consequence": "form-submission", "detail": "POST /login"},
                            }))
                            .into_response(),
                            "handoff" => axum::Json(serde_json::json!({
                                "session_id": "s1", "mode": "human",
                                "url": "https://jira.example.org/", "reason": "login",
                            }))
                            .into_response(),
                            "screenshot" => (
                                [(axum::http::header::CONTENT_TYPE, "image/png")],
                                b"\x89PNG".to_vec(),
                            )
                                .into_response(),
                            _ => axum::http::StatusCode::NO_CONTENT.into_response(),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address.to_string(), seen)
    }

    /// Every verb, over a socket. Pins what serde tests cannot: the token on every call, the
    /// placement under the name `/open` reads, and a refusal surviving as a value.
    #[tokio::test]
    async fn the_six_verbs_reach_the_sidecar_the_way_it_reads_them() {
        let (address, seen) = stub_sidecar().await;
        let client = BrowserClient::new(&address, "tok".into());

        let session = client
            .open(
                "https://jira.example.org/",
                &Placement::project("acme", vec!["https://jira.example.org".into()]),
            )
            .await
            .expect("open");
        assert_eq!(session.id, "s1");
        assert_eq!(session.final_url, "https://jira.example.org/browse");
        assert!(session.refusal.is_none());

        let snapshot = client
            .snapshot("s1", false, 0, 300, "invoices")
            .await
            .expect("snapshot");
        assert_eq!(snapshot.elements[0].element_ref, "e5");

        let result = client.act("s1", "click", "e5", "", "").await.expect("act");
        assert!(result.refused(), "a refusal must survive as a value");

        let ticket = client.handoff("s1", "login").await.expect("handoff");
        assert_eq!(ticket.mode, "human");

        let image = client.screenshot("s1").await.expect("screenshot");
        assert_eq!(&image[..4], b"\x89PNG");

        client.close("s1").await.expect("close");

        let calls = seen.lock().unwrap();
        let verbs = calls
            .iter()
            .map(|call| call["verb"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            verbs,
            vec!["open", "snapshot", "act", "handoff", "screenshot", "close"]
        );
        for call in calls.iter() {
            assert_eq!(
                call["authorization"], "Bearer tok",
                "every call carries the daemon token: {call}"
            );
        }
        assert_eq!(calls[0]["body"]["placement"]["profile"]["kind"], "project");
        assert_eq!(calls[0]["body"]["placement"]["profile"]["id"], "acme");
        // Every cursor a snapshot can carry, asserted by name. A serde round trip cannot catch a
        // field the far side has no home for: it marshals fine and arrives nowhere.
        assert_eq!(calls[1]["body"]["controls_from"], 300);
        assert_eq!(calls[1]["body"]["find"], "invoices");
        assert_eq!(calls[2]["body"]["ref"], "e5");
        assert_eq!(calls[5]["body"]["session_id"], "s1");
    }

    /// A visible open says so INSIDE `placement` (where the Go side reads it), never as a top-level
    /// `visible`. The plain `open` stays headless: no `visible` at all, or false.
    #[tokio::test]
    async fn open_visible_sends_visible_true() {
        let (address, seen) = stub_sidecar().await;
        let client = BrowserClient::new(&address, "tok".into());
        let placement = Placement::project("acme", vec!["https://jira.example.org".into()]);

        client
            .open_visible("https://jira.example.org/", &placement)
            .await
            .expect("open_visible");
        client
            .open("https://jira.example.org/", &placement)
            .await
            .expect("open");

        let calls = seen.lock().unwrap();
        assert_eq!(calls[0]["verb"], "open");
        assert_eq!(
            calls[0]["body"]["placement"]["visible"], true,
            "{}",
            calls[0]
        );
        assert!(
            calls[0]["body"].get("visible").is_none(),
            "visible lives inside placement, not at the top level: {}",
            calls[0]
        );
        assert_eq!(calls[0]["body"]["placement"]["profile"]["id"], "acme");
        assert_eq!(calls[1]["verb"], "open");
        assert_ne!(
            calls[1]["body"]["placement"]["visible"], true,
            "a plain open stays headless: {}",
            calls[1]
        );
        assert!(calls[1]["body"].get("visible").is_none());
    }

    /// The three embedded verbs, over a socket: routes, bearer, body field names, and the reply
    /// types (`Session` for attach, a bare 204 for forget).
    #[tokio::test]
    async fn the_embedded_verbs_reach_the_sidecar_the_way_it_reads_them() {
        use axum::extract::Path;
        use axum::response::IntoResponse as _;
        use axum::routing::post;

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().route(
            "/embedded/{verb}",
            post(
                move |Path(verb): Path<String>,
                      headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorder = recorder.clone();
                    async move {
                        let authorization = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        recorder.lock().unwrap().push(serde_json::json!({
                            "verb": verb,
                            "authorization": authorization,
                            "body": body,
                        }));
                        match verb.as_str() {
                            "prepare" => {
                                axum::Json(serde_json::json!({"proxy_addr": "127.0.0.1:9911"}))
                                    .into_response()
                            }
                            "attach" => axum::Json(serde_json::json!({
                                "id": "s9", "mode": "agent",
                                "requested_url": "https://jira.example.org/",
                                "final_url": "https://jira.example.org/browse",
                            }))
                            .into_response(),
                            _ => axum::http::StatusCode::NO_CONTENT.into_response(),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BrowserClient::new(&address, "tok".into());
        let placement = Placement::project("acme", vec!["https://jira.example.org".into()]);

        let prepared = client
            .embedded_prepare("acme", &placement)
            .await
            .expect("prepare");
        assert_eq!(prepared.proxy_addr, "127.0.0.1:9911");

        let session = client
            .embedded_attach(
                "acme",
                "http://127.0.0.1:9333",
                "n0nce",
                "https://jira.example.org/",
                &placement,
            )
            .await
            .expect("attach");
        assert_eq!(session.id, "s9");
        assert_eq!(session.final_url, "https://jira.example.org/browse");

        client.embedded_forget("acme").await.expect("forget");

        let calls = seen.lock().unwrap();
        let verbs = calls
            .iter()
            .map(|call| call["verb"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert_eq!(verbs, vec!["prepare", "attach", "forget"]);
        for call in calls.iter() {
            assert_eq!(call["authorization"], "Bearer tok", "{call}");
            assert_eq!(call["body"]["project"], "acme", "{call}");
        }
        assert_eq!(calls[0]["body"]["placement"]["profile"]["id"], "acme");
        assert_eq!(calls[1]["body"]["cdp_http"], "http://127.0.0.1:9333");
        assert_eq!(calls[1]["body"]["nonce"], "n0nce");
        assert_eq!(calls[1]["body"]["url"], "https://jira.example.org/");
        assert_eq!(calls[1]["body"]["placement"]["profile"]["kind"], "project");
    }

    /// Detach and reattach post the session id to their own routes; detach accepts a bare 204 and
    /// reattach answers the chain of sites visited while detached.
    #[tokio::test]
    async fn embedded_detach_and_reattach_return_the_chain() {
        use axum::extract::Path;
        use axum::response::IntoResponse as _;
        use axum::routing::post;

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().route(
            "/embedded/{verb}",
            post(
                move |Path(verb): Path<String>,
                      headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorder = recorder.clone();
                    async move {
                        let authorization = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        recorder.lock().unwrap().push(serde_json::json!({
                            "verb": verb,
                            "authorization": authorization,
                            "body": body,
                        }));
                        if verb == "reattach" {
                            return axum::Json(serde_json::json!({
                                "chain": ["https://a.example/", "https://b.example/"]
                            }))
                            .into_response();
                        }
                        axum::http::StatusCode::NO_CONTENT.into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BrowserClient::new(&address, "tok".into());
        client.embedded_detach("s9").await.expect("detach");
        let chain = client.embedded_reattach("s9").await.expect("reattach");
        assert_eq!(chain, vec!["https://a.example/", "https://b.example/"]);

        let calls = seen.lock().unwrap();
        let verbs = calls
            .iter()
            .map(|call| call["verb"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert_eq!(verbs, vec!["detach", "reattach"]);
        for call in calls.iter() {
            assert_eq!(call["authorization"], "Bearer tok", "{call}");
            assert_eq!(call["body"]["session_id"], "s9", "{call}");
        }
    }

    /// A sidecar that is not there: "nothing is listening" must be distinguishable from "the
    /// browser said no", since only one is a fault.
    #[tokio::test]
    async fn a_sidecar_that_is_not_listening_is_unreachable_and_not_a_refusal() {
        // Port 1 on loopback: nothing legitimate binds it, and connecting fails immediately rather
        // than hanging for the call timeout.
        let client = BrowserClient::new("127.0.0.1:1", "tok".into());
        let error = client
            .open("https://example.org/", &Placement::ephemeral("r1"))
            .await
            .expect_err("nothing is listening");
        assert!(matches!(error, BrowserError::Unreachable(_)), "{error}");
    }

    /// `ref` is a keyword here and a field name there; the rename compiles either way and only
    /// fails at runtime.
    #[test]
    fn an_element_ref_crosses_the_language_boundary() {
        let snapshot: Snapshot = serde_json::from_str(
            r#"{"session_id":"s1","url":"https://example.org/","title":"t",
                "elements":[{"ref":"e5","role":"button","name":"Sign in"}]}"#,
        )
        .expect("a snapshot");
        assert_eq!(snapshot.elements[0].element_ref, "e5");
    }

    /// A stub for the person verbs: records the full path and JSON body of every call, and answers
    /// either the happy shapes or a 409 `not_person` on everything. Test-only.
    async fn volante_stub(
        refuse: bool,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::extract::Path;
        use axum::response::IntoResponse as _;
        use axum::routing::post;

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().route(
            "/{*path}",
            post(
                move |Path(path): Path<String>, axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorder = recorder.clone();
                    async move {
                        recorder
                            .lock()
                            .unwrap()
                            .push(serde_json::json!({ "path": path, "body": body }));
                        if refuse {
                            return (
                                axum::http::StatusCode::CONFLICT,
                                axum::Json(serde_json::json!({"error": "not_person"})),
                            )
                                .into_response();
                        }
                        match path.as_str() {
                            "person/end" => axum::Json(serde_json::json!({
                                "chain": ["https://a.example/", "https://b.example/"],
                            }))
                            .into_response(),
                            "input" => (
                                axum::http::StatusCode::ACCEPTED,
                                axum::Json(serde_json::json!({"accepted": 2})),
                            )
                                .into_response(),
                            _ => axum::Json(serde_json::json!({})).into_response(),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address.to_string(), seen)
    }

    /// The four person verbs, by exact path and body keys. The sidecar reads `session`, not
    /// `session_id`, and the seat nonce is the daemon's own and never goes down this wire.
    #[tokio::test]
    async fn volante_person_verbs_reach_the_sidecar_as_the_contract_reads_them() {
        let (address, seen) = volante_stub(false).await;
        let client = BrowserClient::new(&address, "tok".into());

        client.begin_person("s1").await.expect("begin_person");
        let returned = client.end_person("s1").await.expect("end_person");
        assert_eq!(
            returned.chain,
            vec![
                "https://a.example/".to_string(),
                "https://b.example/".to_string()
            ]
        );
        let events = serde_json::json!([{"t": "click", "x": 1, "y": 2}]);
        client
            .person_input("s1", &events)
            .await
            .expect("person_input");
        client
            .answer("s1", "dialog-1", &serde_json::json!("yes"))
            .await
            .expect("answer");

        let calls = seen.lock().unwrap();
        let paths = calls
            .iter()
            .map(|call| call["path"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert_eq!(paths, vec!["person/begin", "person/end", "input", "answer"]);
        assert_eq!(calls[0]["body"], serde_json::json!({"session": "s1"}));
        assert_eq!(calls[1]["body"], serde_json::json!({"session": "s1"}));
        assert_eq!(
            calls[2]["body"],
            serde_json::json!({"session": "s1", "events": events})
        );
        assert_eq!(
            calls[3]["body"],
            serde_json::json!({"session": "s1", "prompt": "dialog-1", "answer": "yes"})
        );
        for call in calls.iter() {
            let body = call["body"].as_object().expect("a JSON object body");
            assert!(
                !body.contains_key("seat_nonce"),
                "no nonce on the wire: {call}"
            );
            assert!(
                !body.contains_key("session_id"),
                "the key is `session`: {call}"
            );
        }
    }

    /// `/input` and `/answer` relay ANY status and body verbatim, so the shell sees the sidecar's
    /// own refusal; `begin_person` treats a non-2xx as an error.
    #[tokio::test]
    async fn volante_relayed_answers_keep_the_sidecar_status_and_body() {
        let (address, _seen) = volante_stub(false).await;
        let client = BrowserClient::new(&address, "tok".into());
        let ok = client
            .person_input("s1", &serde_json::json!([]))
            .await
            .expect("relayed");
        assert_eq!(ok.status, 202);
        let parsed: serde_json::Value = serde_json::from_slice(&ok.body).expect("a JSON body");
        assert_eq!(parsed, serde_json::json!({"accepted": 2}));

        let (address, _seen) = volante_stub(true).await;
        let client = BrowserClient::new(&address, "tok".into());
        let refused = client
            .answer("s1", "p", &serde_json::json!(true))
            .await
            .expect("a refusal is relayed, not an error");
        assert_eq!(refused.status, 409);
        let parsed: serde_json::Value = serde_json::from_slice(&refused.body).expect("a JSON body");
        assert_eq!(parsed, serde_json::json!({"error": "not_person"}));
        let refused = client
            .person_input("s1", &serde_json::json!([]))
            .await
            .expect("relayed");
        assert_eq!(refused.status, 409);

        assert!(
            client.begin_person("s1").await.is_err(),
            "a 409 on begin_person is an error"
        );

        let down = BrowserClient::new("127.0.0.1:1", "tok".into());
        let error = down
            .person_input("s1", &serde_json::json!([]))
            .await
            .expect_err("nothing is listening");
        assert!(matches!(error, BrowserError::Unreachable(_)), "{error}");
    }
}
