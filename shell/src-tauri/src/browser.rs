//! §spec browser-integrado
//!
//! The integrated browser, owner side: every tab is a child webview of the main window, positioned
//! over the `/web` page's content area by the React side. The `owner` environment has no CDP; the
//! `agent` environment is built by `browser_env_ensure` (proxy, CDP port, hidden keepalive webview).
//!
//! **Browser webviews hold no Tauri IPC.** `capabilities/default.json` is scoped to the window
//! `main` and has no `remote` section, so no capability reaches a remote origin. This app also ships
//! no ACL manifest for its own commands, so the only thing standing between a page and these very
//! commands is tauri's rule that a command called from a non-local origin is checked against the ACL
//! (tauri 2.12.1 `webview/mod.rs`, the `has_app_acl_manifest || !is_local` guard) and, with no
//! remote capability, refused. That rule keys on `Webview::is_local_url`, which counts the app's own
//! origins as local: `tauri://`, `*.localhost` custom-protocol hosts (`tauri.localhost` on Windows)
//! and the `devUrl`. [`navigation_allowed`] therefore keeps a browser tab off all of them; without
//! that, typing `http://tauri.localhost/` would hand a tab the whole app's commands.
//!
//! **Threading.** `Window::add_child` blocks on `run_on_main_thread` and waits for the answer, so
//! calling it from the main thread deadlocks. Plain `#[tauri::command]` functions run on the main
//! thread; `browser_tab_create` is therefore `async` and does the build on `spawn_blocking`, never
//! on the main thread. Every other command only queues a message to the main thread and returns.
//!
//! The decisions (secure flag, labels, environment keys, data directories, browser arguments,
//! bounds, the registry, what is shown) are pure functions and plain structs, tested below; what
//! remains is thin glue over the tauri runtime.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::browser_agent::{
    agent_args, cdp_http_of, free_loopback_port, generation_dir_name, is_keepalive_tab_id,
    keepalive_label_for, keepalive_tab_id, owner_args, rebuild_decision, RebuildDecision,
};
use serde::{Deserialize, Serialize};
use tauri::webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder};
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Position, Rect, Size, Url,
    WebviewUrl,
};

/// Every event goes to the main window only: a browser tab's URL and title are the owner's
/// business, and a broadcast would offer them to the pages themselves.
pub(crate) const MAIN_LABEL: &str = "main";

/// `{tabId, url, title, loading, canGoBack, canGoForward, secure}`, on every navigation, title or
/// load change.
const TAB_STATE_EVENT: &str = "browser://tab-state";
/// `{fromTabId, url}`: a page asked for a new window; it was denied and the shell opens a tab.
const NEW_WINDOW_EVENT: &str = "browser://new-window";
/// `{tabId, kind}`: a WebView2 process of that tab died.
#[cfg_attr(not(windows), allow(dead_code))]
const PROCESS_FAILED_EVENT: &str = "browser://process-failed";
/// `{}`: the WebView2 runtime is not installed.
const RUNTIME_MISSING_EVENT: &str = "browser://runtime-missing";
/// `{project, role, closedTabIds}`: the agent environment was rebuilt because `proxyAddr` changed;
/// the listed tabs were closed (the keepalive webview is not among them).
const ENV_REBUILT_EVENT: &str = "browser://env-rebuilt";
/// `{project: null, role: "agent"}`: the no-project agent environment was torn down after its last
/// tab closed; the next agent tab without a project needs a new `browser_env_ensure`.
const ENV_RETIRED_EVENT: &str = "browser://env-retired";

/// The scope of a live tab, for the bind commands: its project (`None` = no project) and role. An
/// unknown tab is `unknown_tab`.
pub(crate) fn tab_scope(app: &AppHandle, tab_id: &str) -> Result<(Option<String>, Role), String> {
    let state = app.state::<Browser>();
    let registry = state.registry();
    let key = registry.env_of(tab_id).ok_or("unknown_tab")?;
    Ok((key.wire_project(), key.role))
}

/// The owner environment's CDP endpoint for a project (`None` = no project): `None` if that
/// environment was not built yet or has no CDP. Read-only; it never creates the environment.
pub(crate) fn owner_cdp_of(app: &AppHandle, project: Option<&str>) -> Option<String> {
    let key = EnvKey::scoped(project, Role::Owner);
    let state = app.state::<Browser>();
    let port = state.registry().env(&key)?.cdp_port?;
    Some(cdp_http_of(port))
}

/// A tab's webview label is this prefix followed by the tab id the React side minted.
const LABEL_PREFIX: &str = "browser-";

/// What wry passes as browser arguments when nobody sets any (wry 0.57 `webview2/mod.rs`): it
/// removes the "mini menu" and SmartScreen. `additional_browser_args` REPLACES this string, so it
/// is restored here and everything extra is appended to it.
///
/// wry also adds `--autoplay-policy=no-user-gesture-required` while its `autoplay` attribute is on
/// (its default). It is left out on purpose: a browser tab should not autoplay media without a
/// gesture, and the main window, which does keep it, is a different environment.
const DEFAULT_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";

// -------------------------------------------------------------------------------------------------
// Pure decisions
// -------------------------------------------------------------------------------------------------

/// Which party a browser environment belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Owner,
    Agent,
}

impl Role {
    fn parse(word: &str) -> Result<Role, String> {
        match word {
            "owner" => Ok(Role::Owner),
            "agent" => Ok(Role::Agent),
            _ => Err("invalid_role".to_string()),
        }
    }

    /// The word the data directory is named by.
    fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Agent => "agent",
        }
    }
}

/// The folder and keepalive word of [`Scope::None`]: its data directory is `browser/none/<role>`
/// and its keepalive id `agent-keepalive-none`. Reserved, so no project may carry it (any case:
/// Windows directory names are case-insensitive), which keeps its folder apart from every project's.
const NO_PROJECT_SCOPE: &str = "none";

/// What an environment belongs to: a project, or no project at all.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Scope {
    Project(String),
    None,
}

impl Scope {
    /// The one word this scope takes in a data directory and in a keepalive id.
    fn dir_name(&self) -> &str {
        match self {
            Scope::Project(id) => id,
            Scope::None => NO_PROJECT_SCOPE,
        }
    }
}

/// An environment is one WebView2 data directory with one fixed argument string, for one scope and
/// one role.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvKey {
    scope: Scope,
    role: Role,
}

impl EnvKey {
    /// Validates both halves; the project becomes a directory name, so it must be path-safe, and it
    /// must not be the reserved no-project word.
    fn new(project: &str, role: &str) -> Result<EnvKey, String> {
        let role = Role::parse(role)?;
        check_project(project)?;
        if project.eq_ignore_ascii_case(NO_PROJECT_SCOPE) {
            return Err("invalid_project".to_string());
        }
        Ok(EnvKey::scoped(Some(project), role))
    }

    /// The no-project environment of `role`.
    fn none(role: Role) -> EnvKey {
        EnvKey {
            scope: Scope::None,
            role,
        }
    }

    /// The key of an already validated project id (`None`: no project). Unchecked; anything from
    /// outside goes through [`EnvKey::parse`].
    fn scoped(project: Option<&str>, role: Role) -> EnvKey {
        match project {
            Some(project) => EnvKey {
                scope: Scope::Project(project.to_string()),
                role,
            },
            None => EnvKey::none(role),
        }
    }

    /// The key for a command's `project` (`null` = no project) and `role` words.
    fn parse(project: Option<&str>, role: &str) -> Result<EnvKey, String> {
        match project {
            Some(project) => EnvKey::new(project, role),
            None => Ok(EnvKey::scoped(None, Role::parse(role)?)),
        }
    }

    fn is_no_project(&self) -> bool {
        self.scope == Scope::None
    }

    /// The project as the events carry it: `null` for the no-project scope.
    fn wire_project(&self) -> Option<String> {
        match &self.scope {
            Scope::Project(id) => Some(id.clone()),
            Scope::None => None,
        }
    }
}

/// Whether the no-project agent environment should be torn down: `key` is that environment, it is
/// registered, and no tab of it is live or being built. Every other environment is persistent.
fn should_retire_none_agent(registry: &Registry, key: &EnvKey) -> bool {
    *key == EnvKey::none(Role::Agent)
        && registry.envs.contains_key(key)
        && registry.tabs_and_creating_of(key).is_empty()
}

/// [`should_retire_none_agent`], and the registered environment is still of `generation` (`None`:
/// any). A creator whose build failed passes the generation it built against, so a rebuild that
/// replaced the environment meanwhile (and so has no tabs yet) is never retired by that failure.
fn should_retire_none_agent_of(registry: &Registry, key: &EnvKey, generation: Option<u32>) -> bool {
    should_retire_none_agent(registry, key)
        && match generation {
            None => true,
            Some(g) => registry
                .envs
                .get(key)
                .is_some_and(|env| env.generation == g),
        }
}

/// Prefix of a tombstone: a stale agent directory renamed away before it is deleted. It does not
/// start with `agent`, so a tombstone is never taken for a generation directory.
const TOMBSTONE_PREFIX: &str = "dead-";

/// The tombstone name for the agent directory `name`, renamed by process `pid` as its `n`th one.
fn tombstone_name(name: &str, pid: u32, n: u32) -> String {
    format!("{TOMBSTONE_PREFIX}{pid}-{n}.{name}")
}

/// Whether `name` is exactly a [`tombstone_name`] of an agent generation directory.
fn is_none_agent_tombstone(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix(TOMBSTONE_PREFIX)
        .and_then(|rest| rest.split_once('.'))
        .and_then(|(tag, original)| tag.split_once('-').map(|(pid, n)| (pid, n, original)))
        .is_some_and(|(pid, n, original)| {
            digits(pid) && digits(n) && agent_generation_of(original).is_some()
        })
}

/// The generation of an agent data directory name (`agent` = 0, `agent-N` = N), `None` for any
/// other name. Only the exact form [`generation_dir_name`] produces is accepted.
fn agent_generation_of(name: &str) -> Option<u32> {
    let generation = match name.strip_prefix("agent") {
        Some("") => 0,
        Some(rest) => rest.strip_prefix('-')?.parse::<u32>().ok()?,
        None => return None,
    };
    (generation_dir_name(generation) == name).then_some(generation)
}

/// The directory names under `browser/none` that are agent generations other than the live one,
/// in the order given. `live_generation` `None` means no agent environment is live: every agent
/// generation is stale. Anything that is not an agent generation (`owner`) is never stale.
fn stale_none_agent_dirs(names: &[String], live_generation: Option<u32>) -> Vec<String> {
    names
        .iter()
        .filter(|name| agent_generation_of(name).is_some_and(|g| Some(g) != live_generation))
        .cloned()
        .collect()
}

/// Names Windows will not let a directory carry, whatever the extension.
const RESERVED_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// A project id is used as one directory name, so anything that could leave that directory, or
/// that the file system would read differently, is refused rather than rewritten: two projects
/// must never end up sharing a profile because their ids sanitised to the same word.
fn check_project(project: &str) -> Result<(), String> {
    let bad = project.is_empty()
        || project.chars().count() > 128
        || project.contains("..")
        || project.starts_with('.')
        || project.ends_with('.')
        || project.starts_with(' ')
        || project.ends_with(' ')
        || project
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c));
    let stem = project
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if bad || RESERVED_NAMES.contains(&stem.as_str()) {
        return Err("invalid_project".to_string());
    }
    Ok(())
}

/// A tab id ends up inside a webview label, which tauri restricts to a small alphabet.
pub(crate) fn check_tab_id(tab_id: &str) -> Result<(), String> {
    let ok = !tab_id.is_empty()
        && !is_keepalive_tab_id(tab_id)
        && tab_id.len() <= 64
        && tab_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err("invalid_tab_id".to_string())
    }
}

fn label_for(tab_id: &str) -> String {
    format!("{LABEL_PREFIX}{tab_id}")
}

/// The tab id behind a webview label, or `None` for any webview that is not a browser tab (the
/// main one, the notch).
fn tab_id_of_label(label: &str) -> Option<&str> {
    label.strip_prefix(LABEL_PREFIX).filter(|id| !id.is_empty())
}

/// `%LOCALAPPDATA%\nucleos\browser\<project>\<role>`, and `...\browser\none\<role>` for the
/// no-project scope; `base` is the local data directory.
fn data_dir(base: &Path, key: &EnvKey) -> PathBuf {
    base.join("nucleos")
        .join("browser")
        .join(key.scope.dir_name())
        .join(key.role.as_str())
}

/// The restored defaults plus `extra`, in the order given. Deterministic: WebView2 refuses a second
/// webview on a data directory whose arguments differ from the first's, so the string built for an
/// environment must be byte-for-byte the same every time. The owner environment passes no extras.
fn browser_args(extra: &[&str]) -> String {
    let mut args = String::from(DEFAULT_BROWSER_ARGS);
    for arg in extra {
        args.push(' ');
        args.push_str(arg);
    }
    args
}

/// Only an `https` page is `secure` (the padlock); `http`, `about:blank` and the rest are not.
fn is_secure(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| u.scheme() == "https")
}

/// Whether a tab may navigate to `url`: web pages and `about:blank`, and never the app's own
/// origins (see the module docs). `dev_url` is `build.devUrl` from the tauri config.
fn navigation_allowed(url: &Url, dev_url: Option<&Url>) -> bool {
    match url.scheme() {
        "http" | "https" => {}
        "about" => return url.as_str().starts_with("about:blank"),
        _ => return false,
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    // `tauri.localhost`, `ipc.localhost`, and every custom protocol on Windows live under here.
    if host.ends_with(".localhost") {
        return false;
    }
    // `localhost:3000` is a dev server the owner wants to browse; only the app's own dev origin is not.
    !dev_url.is_some_and(|dev| dev.origin() == url.origin())
}

/// Whether an iframe may navigate to `raw`. Stricter than nothing, laxer than
/// [`navigation_allowed`]: `about:srcdoc`, `blob:` and `data:` frames are everyday web content and
/// cannot reach the app's origin, so they pass; an unparsable URI or any app origin does not.
#[cfg_attr(not(windows), allow(dead_code))]
fn frame_navigation_allowed(raw: &str, dev_url: Option<&Url>) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    match url.scheme() {
        "about" | "blob" | "data" => true,
        _ => navigation_allowed(&url, dev_url),
    }
}

/// Whether `url` points at this machine: `localhost`, `*.localhost`, 127.0.0.0/8, `::1` (also as an
/// IPv4-mapped address) or the unspecified address. Chromium never sends loopback through a proxy
/// unless told to, so the fence proxy cannot see such requests.
fn is_loopback_url(url: &Url) -> bool {
    use std::net::IpAddr;
    let Some(host) = url.host_str() else {
        return false;
    };
    // `Url` already normalises decimal/hex/octal IPv4 forms; IPv6 comes bracketed.
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

/// [`navigation_allowed`], plus: an agent tab never reaches loopback hosts (user tabs may).
fn navigation_allowed_for(url: &Url, dev_url: Option<&Url>, agent: bool) -> bool {
    navigation_allowed(url, dev_url) && !(agent && is_loopback_url(url))
}

/// A position and size in logical pixels, relative to the main window's client area.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Bounds {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Bounds {
    fn validate(&self) -> Result<(), String> {
        let finite = [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite());
        if finite && self.width > 0.0 && self.height > 0.0 {
            Ok(())
        } else {
            Err("invalid_bounds".to_string())
        }
    }

    fn rect(&self) -> Rect {
        Rect {
            position: Position::Logical(LogicalPosition::new(self.x, self.y)),
            size: Size::Logical(LogicalSize::new(self.width, self.height)),
        }
    }
}

/// What to show: for every browser tab, whether it is visible. `None` hides all; a target that is
/// not one of `tabs` is an error, so a stale id cannot silently blank the page.
fn plan_show(tabs: &[String], target: Option<&str>) -> ShowPlan {
    let known = match target {
        Some(target) => tabs.iter().any(|t| t == target),
        None => true,
    };
    ShowPlan {
        // An unknown target shows nothing, so every tab is hidden before the error is reported.
        visibility: tabs
            .iter()
            .map(|t| (t.clone(), known && Some(t.as_str()) == target))
            .collect(),
        error: (!known).then(|| "unknown_tab".to_string()),
    }
}

/// The outcome of [`plan_show`]: apply `visibility` first, then report `error` if any.
#[derive(Debug, PartialEq, Eq)]
struct ShowPlan {
    visibility: Vec<(String, bool)>,
    error: Option<String>,
}

/// A WebView2 `COREWEBVIEW2_PROCESS_FAILED_KIND` as the word the shell shows.
#[cfg_attr(not(windows), allow(dead_code))]
fn process_failed_kind(kind: i32) -> &'static str {
    match kind {
        0 => "browser_process_exited",
        1 => "render_process_exited",
        2 => "render_process_unresponsive",
        3 => "frame_render_process_exited",
        4 => "utility_process_exited",
        5 => "sandbox_helper_process_exited",
        6 => "gpu_process_exited",
        7 => "ppapi_plugin_process_exited",
        8 => "ppapi_broker_process_exited",
        _ => "unknown_process_exited",
    }
}

/// Best effort: whether a failure to build a webview says "there is no WebView2 runtime". wry
/// reports it as a raw HRESULT (`0x80070002`, file not found) or with the runtime named.
fn looks_like_runtime_missing(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("80070002")
        || (m.contains("webview2")
            && (m.contains("runtime") || m.contains("not installed") || m.contains("not found")))
}

// -------------------------------------------------------------------------------------------------
// Registry
// -------------------------------------------------------------------------------------------------

/// What an environment was created with. Fixed at first creation: the arguments cannot change
/// while any webview still uses the data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvInfo {
    args: String,
    data_dir: PathBuf,
    /// The agent environment's proxy; `None` for the owner.
    proxy_addr: Option<String>,
    /// The agent environment's CDP port; `None` for the owner.
    cdp_port: Option<u16>,
    /// Which `agent[-n]` data directory this build uses; 0 for the owner and a first agent build.
    generation: u32,
}

/// Environments by key, and which environment each tab belongs to. No tauri types: testable bare.
#[derive(Debug, Default)]
pub struct Registry {
    envs: HashMap<EnvKey, EnvInfo>,
    tabs: HashMap<String, EnvKey>,
    /// Tabs whose webview is being built, with whether a close arrived meanwhile.
    creating: HashMap<String, (EnvKey, bool)>,
}

impl Registry {
    /// The environment for `key`, made by `make` the first time and returned unchanged after that.
    fn ensure_env(&mut self, key: &EnvKey, make: impl FnOnce() -> EnvInfo) -> EnvInfo {
        self.envs.entry(key.clone()).or_insert_with(make).clone()
    }

    /// Claims `tab_id` before its webview is built. A live or already-reserved id is `tab_exists`.
    fn reserve_tab(&mut self, tab_id: &str, key: EnvKey) -> Result<(), String> {
        if !self.envs.contains_key(&key) {
            return Err("unknown_env".to_string());
        }
        if self.tabs.contains_key(tab_id) || self.creating.contains_key(tab_id) {
            return Err("tab_exists".to_string());
        }
        self.creating.insert(tab_id.to_string(), (key, false));
        Ok(())
    }

    /// The webview is built: the reservation becomes a live tab. `unknown_tab` if the tab was closed
    /// (or the reservation released) meanwhile; the caller then closes the webview it built.
    fn finish_tab(&mut self, tab_id: &str) -> Result<(), String> {
        match self.creating.remove(tab_id) {
            Some((key, false)) => {
                self.tabs.insert(tab_id.to_string(), key);
                Ok(())
            }
            _ => Err("unknown_tab".to_string()),
        }
    }

    /// Drops a reservation whose build failed. A no-op for a live tab or an unknown id.
    fn release_tab(&mut self, tab_id: &str) {
        self.creating.remove(tab_id);
    }

    /// Removes a live tab, and cancels the creation of one that is still being built.
    fn remove_tab(&mut self, tab_id: &str) -> Option<EnvKey> {
        if let Some((_, cancelled)) = self.creating.get_mut(tab_id) {
            *cancelled = true;
        }
        self.tabs.remove(tab_id)
    }

    /// A copy of the environment registered for `key`, if any.
    fn env(&self, key: &EnvKey) -> Option<EnvInfo> {
        self.envs.get(key).cloned()
    }

    /// Registers `info` for `key`, replacing any previous environment.
    fn replace_env(&mut self, key: &EnvKey, info: EnvInfo) {
        self.envs.insert(key.clone(), info);
    }

    /// Forgets the environment `key`, so a dead one is never reused.
    fn remove_env(&mut self, key: &EnvKey) {
        self.envs.remove(key);
    }

    /// The ids of the tabs of `key` that are live or still being built. A rebuild closes both: it
    /// cancels the reservations, so a tab built against the old generation is closed by its creator.
    fn tabs_and_creating_of(&self, key: &EnvKey) -> Vec<String> {
        let mut ids = self.tabs_of(key);
        ids.extend(
            self.creating
                .iter()
                .filter(|(_, (k, _))| k == key)
                .map(|(id, _)| id.clone()),
        );
        ids
    }

    /// The ids of the live tabs of the environment `key`.
    fn tabs_of(&self, key: &EnvKey) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|(_, k)| *k == key)
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn env_of(&self, tab_id: &str) -> Option<&EnvKey> {
        self.tabs.get(tab_id)
    }

    #[cfg(test)]
    fn has_tab(&self, tab_id: &str) -> bool {
        self.env_of(tab_id).is_some()
    }
}

/// The managed state: the registry behind a lock. Never held across a tauri call that waits.
#[derive(Default)]
pub struct Browser {
    registry: Mutex<Registry>,
    /// Serialises agent-environment ensure calls for the whole build.
    agent_gate: Mutex<()>,
}

impl Browser {
    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// -------------------------------------------------------------------------------------------------
// Events
// -------------------------------------------------------------------------------------------------

/// What the handlers know about a tab between events.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TabInfo {
    url: String,
    title: String,
    loading: bool,
}

impl TabInfo {
    fn new(url: &str) -> TabInfo {
        TabInfo {
            url: url.to_string(),
            title: String::new(),
            loading: false,
        }
    }

    fn to_state(&self, tab_id: &str, can_go_back: bool, can_go_forward: bool) -> TabState {
        TabState {
            tab_id: tab_id.to_string(),
            url: self.url.clone(),
            title: self.title.clone(),
            loading: self.loading,
            can_go_back,
            can_go_forward,
            secure: is_secure(&self.url),
        }
    }
}

type Shared = Arc<Mutex<TabInfo>>;

fn lock(info: &Shared) -> MutexGuard<'_, TabInfo> {
    info.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct TabState {
    tab_id: String,
    url: String,
    title: String,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
    secure: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvRebuilt {
    project: Option<String>,
    role: String,
    closed_tab_ids: Vec<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvRetired {
    project: Option<String>,
    role: String,
}

/// The tab ids behind the labels of closed webviews, in order. Keepalive webviews and labels that
/// are not browser tabs are left out.
fn closed_tab_ids(labels: &[String]) -> Vec<String> {
    labels
        .iter()
        .filter_map(|label| tab_id_of_label(label))
        .filter(|id| !is_keepalive_tab_id(id))
        .map(str::to_string)
        .collect()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NewWindow {
    from_tab_id: String,
    url: String,
}

#[cfg(windows)]
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessFailed {
    tab_id: String,
    kind: &'static str,
}

fn publish(app: &AppHandle, tab_id: &str, info: &Shared, can_go_back: bool, can_go_forward: bool) {
    let state = lock(info).to_state(tab_id, can_go_back, can_go_forward);
    let _ = app.emit_to(MAIN_LABEL, TAB_STATE_EVENT, state);
}

/// Emits the tab's state. On Windows the history flags are read from `ICoreWebView2` on the main
/// thread (where this is called from, and where `with_webview` runs its closure); elsewhere they
/// are `false`: the non-Windows build is owner-only best effort.
fn emit_tab_state(app: &AppHandle, tab_id: &str, info: &Shared) {
    #[cfg(windows)]
    if let Some(webview) = app.get_webview(&label_for(tab_id)) {
        let (app, id, info) = (app.clone(), tab_id.to_string(), info.clone());
        let sent = webview.with_webview({
            let (app, id, info) = (app.clone(), id.clone(), info.clone());
            move |platform| {
                let (back, forward) = history_flags(&platform);
                publish(&app, &id, &info, back, forward);
            }
        });
        if sent.is_ok() {
            return;
        }
        publish(&app, &id, &info, false, false);
        return;
    }
    publish(app, tab_id, info, false, false);
}

#[cfg(windows)]
fn history_flags(platform: &tauri::webview::PlatformWebview) -> (bool, bool) {
    // SAFETY: plain COM call on the controller wry created, made on the thread that owns it.
    let Ok(core) = (unsafe { platform.controller().CoreWebView2() }) else {
        return (false, false);
    };
    core_history_flags(&core)
}

#[cfg(windows)]
fn core_history_flags(
    core: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2,
) -> (bool, bool) {
    // SAFETY: plain COM calls on a live `ICoreWebView2`, made on the thread that owns it.
    unsafe {
        let mut back = Default::default();
        let back_ok = core.CanGoBack(std::ptr::addr_of_mut!(back)).is_ok();
        let mut forward = Default::default();
        let forward_ok = core.CanGoForward(std::ptr::addr_of_mut!(forward)).is_ok();
        (back_ok && back.as_bool(), forward_ok && forward.as_bool())
    }
}

/// Reports `ProcessFailed` of the tab's WebView2 as `browser://process-failed`.
#[cfg(windows)]
fn watch_process_failures(webview: &tauri::Webview, app: &AppHandle, tab_id: &str) {
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND;

    let (app, id) = (app.clone(), tab_id.to_string());
    let _ = webview.with_webview(move |platform| {
        // SAFETY: COM calls on the controller wry created, on the thread that owns it. The handler
        // is reference-counted by COM and lives as long as the WebView2 does.
        unsafe {
            let Ok(core) = platform.controller().CoreWebView2() else {
                return;
            };
            let handler =
                webview2_com::ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    if let Some(args) = args {
                        let _ = args.ProcessFailedKind(&mut kind);
                    }
                    let payload = ProcessFailed {
                        tab_id: id.clone(),
                        kind: process_failed_kind(kind.0),
                    };
                    let _ = app.emit_to(MAIN_LABEL, PROCESS_FAILED_EVENT, payload);
                    // The association ends with the process; the daemon ignores a tab
                    // that has none.
                    crate::browser_bind::clear_binding_in_background(&app, &id);
                    Ok(())
                }));
            let mut token = 0i64;
            let _ = core.add_ProcessFailed(&handler, &mut token);
        }
    });
}

#[cfg(not(windows))]
fn watch_process_failures(_webview: &tauri::Webview, _app: &AppHandle, _tab_id: &str) {}

/// Re-publishes the tab state when its history changes without a page load (`history.pushState`,
/// hash navigations), so `canGoBack`/`canGoForward` do not go stale. Both handlers run on the
/// main thread, so the flags are read straight from the sender.
#[cfg(windows)]
fn watch_history(webview: &tauri::Webview, app: &AppHandle, tab_id: &str, info: &Shared) {
    let (app, id, info) = (app.clone(), tab_id.to_string(), info.clone());
    let _ = webview.with_webview(move |platform| {
        // SAFETY: COM calls on the controller wry created, on the thread that owns it. The handlers
        // are reference-counted by COM and live as long as the WebView2 does.
        unsafe {
            let Ok(core) = platform.controller().CoreWebView2() else {
                return;
            };
            let (h_app, h_id, h_info) = (app.clone(), id.clone(), info.clone());
            let history =
                webview2_com::HistoryChangedEventHandler::create(Box::new(move |sender, _args| {
                    if let Some(core) = sender {
                        let (back, forward) = core_history_flags(&core);
                        publish(&h_app, &h_id, &h_info, back, forward);
                    }
                    Ok(())
                }));
            let mut token = 0i64;
            let _ = core.add_HistoryChanged(&history, &mut token);

            let source =
                webview2_com::SourceChangedEventHandler::create(Box::new(move |sender, _args| {
                    if let Some(core) = sender {
                        let (back, forward) = core_history_flags(&core);
                        publish(&app, &id, &info, back, forward);
                    }
                    Ok(())
                }));
            let mut token = 0i64;
            let _ = core.add_SourceChanged(&source, &mut token);
        }
    });
}

#[cfg(not(windows))]
fn watch_history(_webview: &tauri::Webview, _app: &AppHandle, _tab_id: &str, _info: &Shared) {}

/// Cancels iframe navigations that [`frame_navigation_allowed`] refuses, so a remote page cannot
/// frame the app's own origin (`on_navigation` only sees top-level navigations).
#[cfg(windows)]
fn guard_frames(webview: &tauri::Webview, app: &AppHandle) {
    let dev_url = app.config().build.dev_url.clone();
    let _ = webview.with_webview(move |platform| {
        // SAFETY: COM calls on the controller wry created, on the thread that owns it. The handler
        // is reference-counted by COM and lives as long as the WebView2 does.
        unsafe {
            let Ok(core) = platform.controller().CoreWebView2() else {
                return;
            };
            let handler = webview2_com::NavigationStartingEventHandler::create(Box::new(
                move |_sender, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    // A null `PWSTR` without naming the type: `take` hands the null pointer over.
                    let mut raw = webview2_com::CoTaskMemPWSTR::default().take();
                    let allowed = args.Uri(&mut raw).is_ok()
                        && frame_navigation_allowed(
                            &webview2_com::take_pwstr(raw),
                            dev_url.as_ref(),
                        );
                    if !allowed {
                        let _ = args.SetCancel(true);
                    }
                    Ok(())
                },
            ));
            let mut token = 0i64;
            let _ = core.add_FrameNavigationStarting(&handler, &mut token);
        }
    });
}

#[cfg(not(windows))]
fn guard_frames(_webview: &tauri::Webview, _app: &AppHandle) {}

// -------------------------------------------------------------------------------------------------
// Webview glue
// -------------------------------------------------------------------------------------------------

/// A URL a tab may navigate to, parsed and checked against [`navigation_allowed`].
/// `agent` tabs are also kept off loopback hosts (see [`navigation_allowed_for`]).
fn checked_url(app: &AppHandle, raw: &str, agent: bool) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "invalid_url".to_string())?;
    if navigation_allowed_for(&url, app.config().build.dev_url.as_ref(), agent) {
        Ok(url)
    } else {
        Err("url_not_allowed".to_string())
    }
}

pub(crate) fn webview_of(app: &AppHandle, tab_id: &str) -> Result<tauri::Webview, String> {
    check_tab_id(tab_id)?;
    app.get_webview(&label_for(tab_id))
        .ok_or_else(|| "unknown_tab".to_string())
}

/// The environment for `key`. The owner one is created lazily; the agent one is only built by
/// [`ensure_agent_env`] (through `browser_env_ensure`), so here it is returned if registered and
/// `agent_env_missing` otherwise.
fn ensure_env(app: &AppHandle, key: &EnvKey) -> Result<EnvInfo, String> {
    let state = app.state::<Browser>();
    if key.role == Role::Agent {
        return state
            .registry()
            .env(key)
            .ok_or_else(|| "agent_env_missing".to_string());
    }
    let base = app.path().local_data_dir().map_err(|e| e.to_string())?;
    if let Some(existing) = state.registry().env(key) {
        return Ok(existing);
    }
    // The port is picked outside the registry lock; a lost race just wastes one port.
    let port = if OWNER_CDP {
        Some(free_loopback_port()?)
    } else {
        None
    };
    let mut registry = state.registry();
    Ok(registry.ensure_env(key, || owner_env(data_dir(&base, key), port)))
}

/// Whether the owner environment exposes CDP. Windows only: the
/// args are fixed per WebView2 data directory and the other platforms have no CDP spike. The
/// caller only reaches `ensure_env` when the browser feature is enabled (a tab is being created).
const OWNER_CDP: bool = cfg!(windows);

/// The owner environment: default browser args, plus CDP on `port` when given, and never a proxy.
fn owner_env(data_dir: PathBuf, port: Option<u16>) -> EnvInfo {
    let extra = port.map(owner_args).unwrap_or_default();
    let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    EnvInfo {
        args: browser_args(&refs),
        data_dir,
        proxy_addr: None,
        cdp_port: port,
        generation: 0,
    }
}

/// Whether the agent environment is really isolated. Windows only: its proxy and CDP port travel as
/// WebView2 browser arguments and its storage as a WebView2 data directory; WKWebView and WebKitGTK
/// ignore both, so elsewhere an agent webview would skip the proxy, share the owner's storage and
/// hand out a CDP URL nothing listens on. A `const` like [`OWNER_CDP`], so the Windows-only path
/// stays compiled (and used) on every target.
const AGENT_ENV_SUPPORTED: bool = cfg!(windows);

/// The error the agent environment answers with where [`AGENT_ENV_SUPPORTED`] is false; the
/// frontend reports any `browser_env_ensure` error as `{ ok: false, reason }`.
const AGENT_ENV_UNSUPPORTED: &str = "agent_env_unsupported_platform";

/// Builds (or reuses, or rebuilds) the agent environment of `key` for `proxy_addr`. Blocking-thread
/// only: it calls `add_child`, which must not run on the main thread (see the module docs). Calls
/// are serialised by `Browser::agent_gate`; the registry lock is never held across webview work.
fn ensure_agent_env(app: &AppHandle, key: &EnvKey, proxy_addr: &str) -> Result<EnvInfo, String> {
    if !AGENT_ENV_SUPPORTED {
        return Err(AGENT_ENV_UNSUPPORTED.to_string());
    }
    let state = app.state::<Browser>();
    let _gate = state.agent_gate.lock().unwrap_or_else(|e| e.into_inner());
    let no_project = key.is_no_project();
    if no_project {
        // A no-op once the shell-start sweep ran; otherwise it must happen before this build.
        sweep_none_agent_dirs_once(app);
    }

    let existing = state.registry().env(key);
    let decision = rebuild_decision(
        existing.as_ref().and_then(|e| e.proxy_addr.as_deref()),
        proxy_addr,
    );
    // Labels of the webviews actually closed by a rebuild, for the env-rebuilt event.
    let mut closed_labels: Vec<String> = Vec::new();
    let mut rebuilt = false;
    let generation = match (decision, &existing) {
        (RebuildDecision::Reuse, Some(env)) => return Ok(env.clone()),
        (RebuildDecision::Rebuild, Some(old)) => {
            rebuilt = true;
            // Close every webview of the environment, the keepalive included, before rebuilding.
            let old_keepalive = keepalive_label_for(key.scope.dir_name(), old.generation)?;
            // Tabs still being built are included: removing them cancels the reservation, so the
            // creator closes the webview it built against the old generation.
            let ids = state.registry().tabs_and_creating_of(key);
            for id in ids {
                let label = label_for(&id);
                if let Some(webview) = app.get_webview(&label) {
                    let _ = webview.close();
                    closed_labels.push(label);
                }
                state.registry().remove_tab(&id);
            }
            if let Some(webview) = app.get_webview(&old_keepalive) {
                let _ = webview.close();
            }
            // Always a fresh directory: WebView2 may refuse the old one with new arguments while
            // the old browser process still lingers.
            if no_project {
                next_none_agent_generation()
            } else {
                old.generation + 1
            }
        }
        // The no-project agent environment is disposable: every build gets a directory no earlier
        // build of this process used, since a retired one may still be held by its old process.
        _ if no_project => next_none_agent_generation(),
        _ => 0,
    };

    let built = build_agent_env(app, key, proxy_addr, generation);
    match &built {
        Ok(env) => state.registry().replace_env(key, env.clone()),
        // The old webviews are already closed: drop the stale env so it is never reused.
        Err(_) if rebuilt => state.registry().remove_env(key),
        Err(_) => {}
    }
    if rebuilt {
        let _ = app.emit_to(
            MAIN_LABEL,
            ENV_REBUILT_EVENT,
            EnvRebuilt {
                project: key.wire_project(),
                role: Role::Agent.as_str().to_string(),
                closed_tab_ids: closed_tab_ids(&closed_labels),
            },
        );
    }
    built
}

/// Picks the port, describes the environment of `generation` and starts its keepalive webview.
fn build_agent_env(
    app: &AppHandle,
    key: &EnvKey,
    proxy_addr: &str,
    generation: u32,
) -> Result<EnvInfo, String> {
    // Never describe a proxy or a CDP port the platform's webview would ignore.
    if !AGENT_ENV_SUPPORTED {
        return Err(AGENT_ENV_UNSUPPORTED.to_string());
    }
    let base = app.path().local_data_dir().map_err(|e| e.to_string())?;
    let port = free_loopback_port()?;
    let extra = agent_args(proxy_addr, port);
    let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    let env = EnvInfo {
        args: browser_args(&refs),
        data_dir: data_dir(&base, key).with_file_name(generation_dir_name(generation)),
        proxy_addr: Some(proxy_addr.to_string()),
        cdp_port: Some(port),
        generation,
    };
    create_keepalive(app, key.scope.dir_name(), &env)?;
    Ok(env)
}

/// The next generation of the no-project agent environment, process-wide.
static NONE_AGENT_GENERATION: AtomicU32 = AtomicU32::new(0);
/// Whether this process already swept the stale no-project agent directories.
static NONE_AGENT_SWEPT: AtomicBool = AtomicBool::new(false);

fn next_none_agent_generation() -> u32 {
    NONE_AGENT_GENERATION.fetch_add(1, Ordering::SeqCst)
}

/// `...\browser\none`, the parent of every no-project data directory.
fn none_scope_dir(base: &Path) -> PathBuf {
    base.join("nucleos").join("browser").join(NO_PROJECT_SCOPE)
}

/// The names of the directories directly under `dir`; empty if it cannot be read.
fn dir_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

/// The agent generation directories under `none_dir` right now (none of them live: callers hold
/// `agent_gate` with no no-project agent environment registered).
fn dead_none_agent_dirs(none_dir: &Path) -> Vec<String> {
    stale_none_agent_dirs(&dir_names(none_dir), None)
}

/// Tombstones renamed by this process, for unique tombstone names.
static TOMBSTONE_SEQ: AtomicU32 = AtomicU32::new(0);

/// Deletes the directories `names` under `none_dir`. Each is first renamed to a tombstone, tried up
/// to `attempts` times a short while apart (a closing WebView2 process may still hold it); only
/// tombstones are deleted. On Windows a directory a browser process still uses cannot be renamed,
/// so one that stays locked, possibly the live profile of another shell process sharing this data
/// root, is skipped and never deleted. Tombstones left by an earlier sweep (any process) are
/// deleted too. Blocking: never call it on the main thread.
fn remove_none_agent_dirs(none_dir: &Path, names: Vec<String>, attempts: u32) {
    let pid = std::process::id();
    for name in names {
        let path = none_dir.join(&name);
        for attempt in 0..attempts {
            let n = TOMBSTONE_SEQ.fetch_add(1, Ordering::SeqCst);
            let tomb = none_dir.join(tombstone_name(&name, pid, n));
            if std::fs::rename(&path, &tomb).is_ok() || !path.exists() {
                break;
            }
            if attempt + 1 < attempts {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    remove_none_agent_tombstones(none_dir, attempts);
}

/// Deletes every tombstone under `none_dir`, each tried up to `attempts` times a short while apart.
/// One that cannot be deleted is left for the next sweep. Blocking: never on the main thread.
fn remove_none_agent_tombstones(none_dir: &Path, attempts: u32) {
    let tombs = dir_names(none_dir)
        .into_iter()
        .filter(|name| is_none_agent_tombstone(name));
    for name in tombs {
        let path = none_dir.join(name);
        for attempt in 0..attempts {
            if std::fs::remove_dir_all(&path).is_ok() || !path.exists() {
                break;
            }
            if attempt + 1 < attempts {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// Deletes the agent directories and tombstones under `none_dir`, none of them live (`owner` is
/// kept), and returns the highest agent generation still there because it could not be removed.
fn sweep_none_agent_dirs(none_dir: &Path) -> Option<u32> {
    remove_none_agent_dirs(none_dir, dead_none_agent_dirs(none_dir), 1);
    dir_names(none_dir)
        .iter()
        .filter_map(|name| agent_generation_of(name))
        .max()
}

/// Once per process: deletes the agent directories an earlier run left behind, and makes the
/// generation counter skip any that is still locked, so a build never lands on a directory an old
/// browser process may hold. Called under `agent_gate`.
fn sweep_none_agent_dirs_once(app: &AppHandle) {
    if NONE_AGENT_SWEPT.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(base) = app.path().local_data_dir() else {
        return;
    };
    if let Some(max) = sweep_none_agent_dirs(&none_scope_dir(&base)) {
        NONE_AGENT_GENERATION.fetch_max(max.saturating_add(1), Ordering::SeqCst);
    }
}

/// The shell-start sweep of `browser/none/agent*`, off the main thread since the deletes block. An
/// agent build that gets `agent_gate` first runs the same sweep itself, so no build precedes it.
pub(crate) fn sweep_none_agent_dirs_at_startup(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let state = app.state::<Browser>();
        let _gate = state.agent_gate.lock().unwrap_or_else(|e| e.into_inner());
        sweep_none_agent_dirs_once(&app);
    });
}

/// Tears down the no-project agent environment once its last tab is gone: closes the keepalive,
/// forgets the environment, tells the shell and deletes its directories. Blocking-thread only: it
/// takes `agent_gate`, which an agent build holds across `add_child` (a main-thread wait).
/// `generation` `Some` retires only that generation (see [`should_retire_none_agent_of`]).
fn retire_none_agent(app: &AppHandle, generation: Option<u32>) {
    let state = app.state::<Browser>();
    let key = EnvKey::none(Role::Agent);
    let none_dir = app.path().local_data_dir().ok().map(|b| none_scope_dir(&b));
    let dead = {
        let _gate = state.agent_gate.lock().unwrap_or_else(|e| e.into_inner());
        // Re-checked under the gate: a tab may have been opened since the close was seen.
        let env = {
            let registry = state.registry();
            if !should_retire_none_agent_of(&registry, &key, generation) {
                return;
            }
            registry.env(&key)
        };
        if let Some(env) = env {
            if let Ok(label) = keepalive_label_for(key.scope.dir_name(), env.generation) {
                if let Some(webview) = app.get_webview(&label) {
                    let _ = webview.close();
                }
            }
        }
        state.registry().remove_env(&key);
        // Listed under the gate: every generation that exists now is dead, and a later build takes
        // a higher one that is not in this list.
        none_dir
            .as_deref()
            .map(dead_none_agent_dirs)
            .unwrap_or_default()
    };
    let _ = app.emit_to(
        MAIN_LABEL,
        ENV_RETIRED_EVENT,
        EnvRetired {
            project: key.wire_project(),
            role: Role::Agent.as_str().to_string(),
        },
    );
    if let Some(none_dir) = none_dir {
        remove_none_agent_dirs(&none_dir, dead, 8);
    }
}

/// The hidden `about:blank` webview that keeps the agent environment's browser process (and so its
/// CDP port) alive. Built with a plain builder: no tab state, no handlers, no events.
fn create_keepalive(app: &AppHandle, project: &str, env: &EnvInfo) -> Result<(), String> {
    let window = app
        .get_window(MAIN_LABEL)
        .ok_or_else(|| "no_main_window".to_string())?;
    let blank = Url::parse("about:blank").map_err(|e| e.to_string())?;
    let builder = WebviewBuilder::new(
        keepalive_label_for(project, env.generation)?,
        WebviewUrl::External(blank),
    )
    .data_directory(env.data_dir.clone())
    .additional_browser_args(&env.args)
    .disable_drag_drop_handler();
    match window.add_child(
        builder,
        LogicalPosition::new(0.0, 0.0),
        LogicalSize::new(1.0, 1.0),
    ) {
        Ok(webview) => {
            let _ = webview.hide();
            Ok(())
        }
        Err(e) => {
            let message = e.to_string();
            if looks_like_runtime_missing(&message) {
                let _ = app.emit_to(MAIN_LABEL, RUNTIME_MISSING_EVENT, serde_json::json!({}));
            }
            Err(message)
        }
    }
}

fn build_webview(
    app: &AppHandle,
    tab_id: &str,
    url: Url,
    env: &EnvInfo,
    info: &Shared,
) -> WebviewBuilder<tauri::Wry> {
    let dev_url = app.config().build.dev_url.clone();

    let (nav_app, nav_id, nav_info) = (app.clone(), tab_id.to_string(), info.clone());
    let (win_app, win_id) = (app.clone(), tab_id.to_string());
    let (load_app, load_id, load_info) = (app.clone(), tab_id.to_string(), info.clone());
    let (title_app, title_id, title_info) = (app.clone(), tab_id.to_string(), info.clone());
    let win_dev_url = dev_url.clone();
    // Only the agent environment has a proxy.
    let agent = env.proxy_addr.is_some();

    WebviewBuilder::new(label_for(tab_id), WebviewUrl::External(url))
        .data_directory(env.data_dir.clone())
        .additional_browser_args(&env.args)
        // The page handles its own drops; tauri's handler would turn a file dropped on a tab into
        // the app's `files://dropped`.
        .disable_drag_drop_handler()
        .on_navigation(move |next| {
            if !navigation_allowed_for(next, dev_url.as_ref(), agent) {
                return false;
            }
            {
                let mut tab = lock(&nav_info);
                tab.url = next.to_string();
                tab.loading = true;
            }
            emit_tab_state(&nav_app, &nav_id, &nav_info);
            true
        })
        .on_new_window(move |requested, _features| {
            if navigation_allowed_for(&requested, win_dev_url.as_ref(), agent) {
                let payload = NewWindow {
                    from_tab_id: win_id.clone(),
                    url: requested.to_string(),
                };
                let _ = win_app.emit_to(MAIN_LABEL, NEW_WINDOW_EVENT, payload);
            }
            NewWindowResponse::Deny
        })
        .on_page_load(move |_webview, payload| {
            {
                let mut tab = lock(&load_info);
                tab.url = payload.url().to_string();
                tab.loading = matches!(payload.event(), PageLoadEvent::Started);
            }
            emit_tab_state(&load_app, &load_id, &load_info);
        })
        .on_document_title_changed(move |_webview, title| {
            lock(&title_info).title = title;
            emit_tab_state(&title_app, &title_id, &title_info);
        })
}

/// Runs on a blocking thread, never the main one: see the module docs.
fn create_tab(
    app: &AppHandle,
    key: EnvKey,
    tab_id: String,
    url: Url,
    bounds: Bounds,
) -> Result<(), String> {
    let state = app.state::<Browser>();
    // For an agent tab the env lookup and the reservation happen under `agent_gate`, so they are
    // atomic with a rebuild: a rebuild either finished before (new generation seen) or starts after
    // (and cancels this reservation). `ensure_agent_env` never calls this function, so the gate is
    // never taken twice in one task. The gate is released before the webview is built.
    let gate = (key.role == Role::Agent)
        .then(|| state.agent_gate.lock().unwrap_or_else(|e| e.into_inner()));
    let env = ensure_env(app, &key)?;
    // Reserved before `add_child`, so a close that arrives while the webview is being built is seen.
    state.registry().reserve_tab(&tab_id, key.clone())?;
    drop(gate);
    let result = create_reserved(app, &tab_id, url, bounds, &env);
    if result.is_err() {
        // Covers a failed build and a failed `finish_tab` (closed while being built): a close then
        // found no live tab, so it did not retire, and this may have been the last tab.
        let retire = {
            let mut registry = state.registry();
            // A no-op once `finish_tab` ran; frees the id when the build failed before it.
            registry.release_tab(&tab_id);
            should_retire_none_agent_of(&registry, &key, Some(env.generation))
        };
        if retire {
            // Already on a blocking thread with `agent_gate` released, which the retire takes.
            retire_none_agent(app, Some(env.generation));
        }
    }
    result
}

/// The part of [`create_tab`] that runs with the id reserved. Any error after `add_child` closes
/// the webview, so none is left behind without a registry entry.
fn create_reserved(
    app: &AppHandle,
    tab_id: &str,
    url: Url,
    bounds: Bounds,
    env: &EnvInfo,
) -> Result<(), String> {
    let window = app
        .get_window(MAIN_LABEL)
        .ok_or_else(|| "no_main_window".to_string())?;

    let info: Shared = Arc::new(Mutex::new(TabInfo::new(url.as_str())));
    let builder = build_webview(app, tab_id, url, env, &info);
    let webview = match window.add_child(
        builder,
        LogicalPosition::new(bounds.x, bounds.y),
        LogicalSize::new(bounds.width, bounds.height),
    ) {
        Ok(webview) => webview,
        Err(e) => {
            let message = e.to_string();
            if looks_like_runtime_missing(&message) {
                let _ = app.emit_to(MAIN_LABEL, RUNTIME_MISSING_EVENT, serde_json::json!({}));
            }
            return Err(message);
        }
    };
    // Born hidden: `browser_tabs_show` decides what is on screen.
    let _ = webview.hide();
    watch_process_failures(&webview, app, tab_id);
    watch_history(&webview, app, tab_id, &info);
    guard_frames(&webview, app);
    // Bind the result so the registry guard is dropped before the webview is closed.
    let finished = app.state::<Browser>().registry().finish_tab(tab_id);
    if finished.is_err() {
        // Closed while it was being built: the close found no webview, so this one is ours to close.
        let _ = webview.close();
    }
    finished
}

// -------------------------------------------------------------------------------------------------
// Commands
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct EnsureReply {
    /// The environment's CDP endpoint. `None` only for an owner environment without CDP (not
    /// Windows).
    cdp_http: Option<String>,
}

/// Accepts only `host:port` for the agent proxy, since the value is spliced into
/// `--proxy-server=http://{proxy_addr}`: a hostname/IPv4 of `[A-Za-z0-9.-]` or a bracketed IPv6
/// literal, then a numeric, nonzero `u16` port. Anything else (spaces, commas, semicolons, slashes,
/// `=`, `@`, quotes, a scheme) could smuggle extra browser flags or redirect the proxy.
fn check_proxy_addr(addr: &str) -> Result<(), String> {
    let bad = || "agent_proxy_invalid".to_string();
    let (host, port) = addr.rsplit_once(':').ok_or_else(bad)?;
    let host_ok = if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
    } else {
        !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    };
    let port_ok = !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p != 0);
    if host_ok && port_ok {
        Ok(())
    } else {
        Err(bad())
    }
}

/// `async` so tauri runs it off the main thread; the agent build (which calls `add_child`) goes to
/// `spawn_blocking`. `proxy_addr` is required for the agent environment and refused for the owner.
/// `project` `null` is the no-project scope.
#[tauri::command]
pub async fn browser_env_ensure(
    app: AppHandle,
    project: Option<String>,
    role: String,
    proxy_addr: Option<String>,
) -> Result<EnsureReply, String> {
    let key = EnvKey::parse(project.as_deref(), &role)?;
    match key.role {
        Role::Owner => {
            if proxy_addr.is_some() {
                return Err("owner_proxy_unexpected".to_string());
            }
            let env = ensure_env(&app, &key)?;
            Ok(EnsureReply {
                cdp_http: env.cdp_port.map(cdp_http_of),
            })
        }
        Role::Agent => {
            let proxy = proxy_addr
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .ok_or_else(|| "agent_proxy_required".to_string())?;
            check_proxy_addr(&proxy)?;
            keepalive_tab_id(key.scope.dir_name())?;
            let env =
                tauri::async_runtime::spawn_blocking(move || ensure_agent_env(&app, &key, &proxy))
                    .await
                    .map_err(|e| e.to_string())??;
            let port = env
                .cdp_port
                .ok_or_else(|| "agent_env_missing".to_string())?;
            Ok(EnsureReply {
                cdp_http: Some(cdp_http_of(port)),
            })
        }
    }
}

/// `async` so tauri runs it off the main thread, and the build itself on `spawn_blocking`: see the
/// module docs on `add_child`. `project` `null` is the no-project scope.
#[tauri::command]
pub async fn browser_tab_create(
    app: AppHandle,
    project: Option<String>,
    role: String,
    tab_id: String,
    url: String,
    bounds: Bounds,
) -> Result<(), String> {
    let key = EnvKey::parse(project.as_deref(), &role)?;
    check_tab_id(&tab_id)?;
    bounds.validate()?;
    let url = checked_url(&app, &url, key.role == Role::Agent)?;
    tauri::async_runtime::spawn_blocking(move || create_tab(&app, key, tab_id, url, bounds))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn browser_tab_navigate(app: AppHandle, tab_id: String, url: String) -> Result<(), String> {
    let webview = webview_of(&app, &tab_id)?;
    let agent = app
        .state::<Browser>()
        .registry()
        .env_of(&tab_id)
        .is_some_and(|k| k.role == Role::Agent);
    let url = checked_url(&app, &url, agent)?;
    webview.navigate(url).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy)]
enum History {
    Back,
    Forward,
    Stop,
}

fn history(app: &AppHandle, tab_id: &str, action: History) -> Result<(), String> {
    let webview = webview_of(app, tab_id)?;
    #[cfg(windows)]
    {
        webview
            .with_webview(move |platform| {
                // SAFETY: COM calls on the controller wry created, on the thread that owns it.
                unsafe {
                    if let Ok(core) = platform.controller().CoreWebView2() {
                        let _ = match action {
                            History::Back => core.GoBack(),
                            History::Forward => core.GoForward(),
                            History::Stop => core.Stop(),
                        };
                    }
                }
            })
            .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let script = match action {
            History::Back => "history.back()",
            History::Forward => "history.forward()",
            History::Stop => "window.stop()",
        };
        webview.eval(script).map_err(|e| e.to_string())
    }
}

#[tauri::command]
pub fn browser_tab_back(app: AppHandle, tab_id: String) -> Result<(), String> {
    history(&app, &tab_id, History::Back)
}

#[tauri::command]
pub fn browser_tab_forward(app: AppHandle, tab_id: String) -> Result<(), String> {
    history(&app, &tab_id, History::Forward)
}

#[tauri::command]
pub fn browser_tab_stop(app: AppHandle, tab_id: String) -> Result<(), String> {
    history(&app, &tab_id, History::Stop)
}

#[tauri::command]
pub fn browser_tab_reload(app: AppHandle, tab_id: String) -> Result<(), String> {
    webview_of(&app, &tab_id)?
        .reload()
        .map_err(|e| e.to_string())
}

/// Shows exactly `tab_id` at `bounds` and hides every other browser webview; `None` hides all.
#[tauri::command]
pub fn browser_tabs_show(
    app: AppHandle,
    tab_id: Option<String>,
    bounds: Option<Bounds>,
) -> Result<(), String> {
    let rect = match &tab_id {
        Some(id) => {
            check_tab_id(id)?;
            let bounds = bounds.ok_or_else(|| "bounds_required".to_string())?;
            bounds.validate()?;
            Some(bounds.rect())
        }
        None => None,
    };
    let window = app
        .get_window(MAIN_LABEL)
        .ok_or_else(|| "no_main_window".to_string())?;
    // Every browser webview of the window, not only the registered ones.
    let tabs: Vec<String> = window
        .webviews()
        .iter()
        .filter_map(|w| tab_id_of_label(w.label()))
        .filter(|id| !is_keepalive_tab_id(id))
        .map(str::to_string)
        .collect();

    // Apply the plan even when it carries an error: an unknown target must still hide the others.
    let plan = plan_show(&tabs, tab_id.as_deref());
    let mut first_error = None;
    for (id, visible) in plan.visibility {
        let Some(webview) = app.get_webview(&label_for(&id)) else {
            continue;
        };
        let done = match (visible, rect) {
            (true, Some(rect)) => webview.set_bounds(rect).and_then(|_| webview.show()),
            _ => webview.hide(),
        };
        if let Err(e) = done {
            if first_error.is_none() {
                first_error = Some(e.to_string());
            }
        }
    }
    if let Some(error) = plan.error {
        return Err(error);
    }
    first_error.map_or(Ok(()), Err)
}

/// Closing the last tab of the no-project agent environment also retires that environment (see
/// [`retire_none_agent`]); every other environment outlives its tabs.
#[tauri::command]
pub fn browser_tab_close(app: AppHandle, tab_id: String) -> Result<(), String> {
    check_tab_id(&tab_id)?;
    let state = app.state::<Browser>();
    let mut registry = state.registry();
    let removed = registry.remove_tab(&tab_id);
    let was_owner = removed.as_ref().is_some_and(|k| k.role == Role::Owner);
    let retire = removed.is_some_and(|key| should_retire_none_agent(&registry, &key));
    drop(registry);
    if was_owner {
        // An owner tab's association ends with the tab.
        crate::browser_bind::clear_binding_in_background(&app, &tab_id);
    }
    let closed = match app.get_webview(&label_for(&tab_id)) {
        Some(webview) => webview.close().map_err(|e| e.to_string()),
        None => Ok(()),
    };
    if retire {
        // Off the main thread: the retire takes `agent_gate` (see `retire_none_agent`).
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || retire_none_agent(&app, None));
    }
    closed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn envkey_none_scope_is_distinct_from_every_project() {
        assert_ne!(
            EnvKey::none(Role::Owner),
            EnvKey::new("p", "owner").unwrap()
        );
        assert_ne!(
            EnvKey::none(Role::Agent),
            EnvKey::new("p", "agent").unwrap()
        );
        assert_eq!(EnvKey::scoped(None, Role::Owner), EnvKey::none(Role::Owner));
        assert_eq!(EnvKey::scoped(None, Role::Agent), EnvKey::none(Role::Agent));
        assert_ne!(EnvKey::none(Role::Owner), EnvKey::none(Role::Agent));
        assert_eq!(
            EnvKey::scoped(Some("p"), Role::Owner),
            EnvKey::new("p", "owner").unwrap()
        );
    }

    #[test]
    fn envkey_refuses_a_project_named_none() {
        for project in ["none", "None", "NONE"] {
            for role in ["owner", "agent"] {
                assert_eq!(
                    EnvKey::parse(Some(project), role),
                    Err("invalid_project".to_string()),
                    "{project} {role}"
                );
            }
        }
    }

    #[test]
    fn envkey_keeps_the_wire_format_of_a_project_id_or_null() {
        let none = EnvKey::parse(None, "agent").unwrap();
        assert_eq!(none.scope, Scope::None);
        assert_eq!(none.wire_project(), None);
        let proj = EnvKey::parse(Some("proj"), "agent").unwrap();
        assert_eq!(proj.scope, Scope::Project("proj".to_string()));
        assert_eq!(proj.wire_project(), Some("proj".to_string()));
        assert_eq!(EnvKey::parse(None, "root"), Err("invalid_role".to_string()));
    }

    #[test]
    fn the_no_project_folder_and_a_project_folder_are_two_different_folders() {
        let base = Path::new("base");
        let browser: PathBuf = ["base", "nucleos", "browser"].iter().collect();
        for role in ["owner", "agent"] {
            let none = data_dir(base, &EnvKey::parse(None, role).unwrap());
            let proj = data_dir(base, &EnvKey::parse(Some("p1"), role).unwrap());
            assert_eq!(none, browser.join("none").join(role));
            assert_eq!(proj, browser.join("p1").join(role));
            assert_ne!(none, proj);
        }
    }

    #[test]
    fn the_sweep_deletes_the_no_project_agent_folders_and_keeps_the_owner_one() {
        let base = tempfile::tempdir().unwrap();
        let none_dir = none_scope_dir(base.path());
        let agent = data_dir(base.path(), &EnvKey::none(Role::Agent));
        let owner = data_dir(base.path(), &EnvKey::none(Role::Owner));
        let later = agent.with_file_name(generation_dir_name(2));
        let tombstone = none_dir.join(tombstone_name("agent-1", 1, 0));
        let project = data_dir(base.path(), &key("p1", Role::Agent));
        for dir in [&agent, &owner, &later, &tombstone, &project] {
            std::fs::create_dir_all(dir.join("Default")).unwrap();
        }

        assert_eq!(sweep_none_agent_dirs(&none_dir), None);

        assert!(!agent.exists());
        assert!(!later.exists());
        assert!(!tombstone.exists());
        assert!(owner.join("Default").exists());
        assert!(project.join("Default").exists());
        assert_eq!(dir_names(&none_dir), vec!["owner".to_string()]);
    }

    #[test]
    fn the_shell_sweeps_the_no_project_agent_folders_at_startup() {
        assert!(include_str!("lib.rs")
            .contains("browser::sweep_none_agent_dirs_at_startup(app.handle());"));
    }

    #[test]
    fn data_dir_of_the_no_project_scope_is_browser_none_role() {
        let base = Path::new("base");
        let root = base.join("nucleos").join("browser");
        assert_eq!(
            data_dir(base, &EnvKey::none(Role::Owner)),
            root.join("none").join("owner")
        );
        assert_eq!(
            data_dir(base, &EnvKey::none(Role::Agent)),
            root.join("none").join("agent")
        );
        assert_eq!(
            data_dir(base, &EnvKey::new("proj", "owner").unwrap()),
            root.join("proj").join("owner")
        );
    }

    #[test]
    fn registry_keeps_no_project_and_project_environments_apart() {
        let mut reg = Registry::default();
        let none = EnvKey::none(Role::Agent);
        let proj = EnvKey::new("proj", "agent").unwrap();
        reg.ensure_env(&none, || env("none-args"));
        reg.ensure_env(&proj, || env("proj-args"));
        assert_eq!(reg.env(&none).unwrap().args, "none-args");
        assert_eq!(reg.env(&proj).unwrap().args, "proj-args");

        reg.reserve_tab("t-none", none.clone()).unwrap();
        reg.finish_tab("t-none").unwrap();
        reg.reserve_tab("t-proj", proj.clone()).unwrap();
        reg.finish_tab("t-proj").unwrap();
        assert_eq!(reg.tabs_of(&none), vec!["t-none".to_string()]);
        assert_eq!(reg.tabs_of(&proj), vec!["t-proj".to_string()]);

        assert_eq!(reg.remove_tab("t-none"), Some(none.clone()));
        assert!(reg.tabs_of(&none).is_empty());
        assert_eq!(reg.tabs_of(&proj), vec!["t-proj".to_string()]);
    }

    #[test]
    fn the_no_project_agent_env_retires_only_when_its_last_tab_is_gone() {
        let none = EnvKey::none(Role::Agent);
        let mut reg = Registry::default();
        reg.ensure_env(&none, || env("a"));
        assert!(should_retire_none_agent(&reg, &none));

        reg.reserve_tab("t1", none.clone()).unwrap();
        assert!(!should_retire_none_agent(&reg, &none), "creating");
        reg.finish_tab("t1").unwrap();
        assert!(!should_retire_none_agent(&reg, &none), "live");
        reg.remove_tab("t1");
        assert!(should_retire_none_agent(&reg, &none));

        let owner = EnvKey::none(Role::Owner);
        let proj = EnvKey::new("proj", "agent").unwrap();
        reg.ensure_env(&owner, || env("o"));
        reg.ensure_env(&proj, || env("p"));
        assert!(!should_retire_none_agent(&reg, &owner));
        assert!(!should_retire_none_agent(&reg, &proj));
    }

    #[test]
    fn stale_none_agent_dirs_are_everything_but_the_live_generation() {
        // generation_dir_name: generation 0 -> `agent`, N -> `agent-N`. `owner` is never touched.
        let names = labels(&["agent", "agent-1", "agent-2", "owner"]);
        assert_eq!(
            stale_none_agent_dirs(&names, Some(1)),
            labels(&["agent", "agent-2"])
        );
        assert_eq!(
            stale_none_agent_dirs(&names, Some(0)),
            labels(&["agent-1", "agent-2"])
        );
        assert_eq!(
            stale_none_agent_dirs(&names, None),
            labels(&["agent", "agent-1", "agent-2"])
        );
    }

    #[test]
    fn env_rebuilt_payload_has_a_null_project_for_the_no_project_scope() {
        let rebuilt = EnvRebuilt {
            project: None,
            role: "agent".to_string(),
            closed_tab_ids: vec!["a".to_string()],
        };
        let json = serde_json::to_string(&rebuilt).unwrap();
        assert!(json.contains("\"project\":null"), "{json}");
        assert!(json.contains("\"closedTabIds\":[\"a\"]"), "{json}");

        let retired = EnvRetired {
            project: None,
            role: "agent".to_string(),
        };
        let json = serde_json::to_string(&retired).unwrap();
        assert!(json.contains("\"project\":null"), "{json}");
        assert!(json.contains("\"role\":\"agent\""), "{json}");
    }

    #[test]
    fn check_proxy_addr_accepts_host_port_only() {
        for good in [
            "127.0.0.1:8080",
            "localhost:1",
            "my-host.local:65535",
            "[::1]:3128",
        ] {
            assert!(check_proxy_addr(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ":80",
            "127.0.0.1",
            "127.0.0.1:",
            "127.0.0.1:0",
            "127.0.0.1:65536",
            "127.0.0.1:+80",
            "127.0.0.1:80 --no-sandbox",
            "a,b:80",
            "a;b:80",
            "a/b:80",
            "http://127.0.0.1:80",
            "a=b:80",
            "u@127.0.0.1:80",
            "\"x\":80",
            "::1:80",
            "[]:80",
            "[::1:80",
            "[g::1]:80",
        ] {
            assert!(check_proxy_addr(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn closed_tab_ids_maps_labels_in_order() {
        let got = closed_tab_ids(&labels(&["browser-b", "browser-a", "browser-c"]));
        assert_eq!(got, vec!["b", "a", "c"]);
    }

    #[test]
    fn closed_tab_ids_excludes_keepalive_labels() {
        let got = closed_tab_ids(&labels(&[
            "browser-a",
            "browser-agent-keepalive-p",
            "browser-b",
        ]));
        assert_eq!(got, vec!["a", "b"]);
    }

    #[test]
    fn closed_tab_ids_skips_labels_without_prefix() {
        let got = closed_tab_ids(&labels(&["main", "notch", "browser-", "browser-a"]));
        assert_eq!(got, vec!["a"]);
    }

    #[test]
    fn closed_tab_ids_of_nothing_is_empty() {
        assert!(closed_tab_ids(&[]).is_empty());
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn key(project: &str, role: Role) -> EnvKey {
        EnvKey {
            scope: Scope::Project(project.to_string()),
            role,
        }
    }

    fn env(args: &str) -> EnvInfo {
        EnvInfo {
            args: args.to_string(),
            data_dir: PathBuf::from("d"),
            proxy_addr: None,
            cdp_port: None,
            generation: 0,
        }
    }

    #[test]
    fn owner_and_agent_envs_of_one_project_are_distinct() {
        let owner = EnvKey::new("p", "owner").unwrap();
        let agent = EnvKey::new("p", "agent").unwrap();
        assert_ne!(owner, agent);
        let base = Path::new("base");
        assert_ne!(data_dir(base, &owner), data_dir(base, &agent));
        assert!(data_dir(base, &agent).ends_with("agent"));

        let mut registry = Registry::default();
        let a = registry.ensure_env(&owner, || env("owner-args"));
        let b = registry.ensure_env(&agent, || env("agent-args"));
        assert_eq!(a.args, "owner-args");
        assert_eq!(b.args, "agent-args");
        assert_eq!(
            registry.ensure_env(&owner, || env("other")).args,
            "owner-args"
        );
    }

    #[test]
    fn registry_env_replace_and_tabs_of() {
        let owner = key("p", Role::Owner);
        let agent = key("p", Role::Agent);
        let mut registry = Registry::default();
        assert_eq!(registry.env(&agent), None);
        registry.replace_env(&agent, env("one"));
        assert_eq!(registry.env(&agent), Some(env("one")));
        registry.replace_env(&agent, env("two"));
        assert_eq!(registry.env(&agent).unwrap().args, "two");
        assert_eq!(registry.env(&owner), None);

        registry.replace_env(&owner, env("o"));
        registry.reserve_tab("t1", agent.clone()).unwrap();
        registry.finish_tab("t1").unwrap();
        registry.reserve_tab("t2", owner.clone()).unwrap();
        registry.finish_tab("t2").unwrap();
        assert_eq!(registry.tabs_of(&agent), vec!["t1".to_string()]);
        assert_eq!(registry.tabs_of(&owner), vec!["t2".to_string()]);
        registry.remove_tab("t1");
        assert!(registry.tabs_of(&agent).is_empty());
    }

    #[test]
    fn keepalive_tab_ids_are_refused_as_tab_ids() {
        assert_eq!(
            check_tab_id("agent-keepalive-p"),
            Err("invalid_tab_id".to_string())
        );
    }

    #[test]
    fn agent_generation_dirs_are_siblings_of_the_base_dir() {
        let agent = EnvKey::new("p", "agent").unwrap();
        let base = Path::new("base");
        let g = data_dir(base, &agent).with_file_name(generation_dir_name(2));
        assert!(g.ends_with("agent-2"));
        assert_eq!(g.parent(), data_dir(base, &agent).parent());
    }

    #[test]
    fn only_https_is_secure() {
        assert!(is_secure("https://example.com/a"));
        assert!(!is_secure("http://example.com/"));
        assert!(!is_secure("about:blank"));
        assert!(!is_secure("not a url"));
        assert!(!is_secure(""));
    }

    #[test]
    fn labels_round_trip_and_foreign_labels_are_not_tabs() {
        assert_eq!(label_for("abc-1"), "browser-abc-1");
        assert_eq!(tab_id_of_label("browser-abc-1"), Some("abc-1"));
        assert_eq!(tab_id_of_label(&label_for("x_y")), Some("x_y"));
        assert_eq!(tab_id_of_label("main"), None);
        assert_eq!(tab_id_of_label("notch"), None);
        assert_eq!(tab_id_of_label("browser-"), None);
    }

    #[test]
    fn tab_ids_keep_to_the_label_alphabet() {
        assert!(check_tab_id("3f2a9c1e-77aa-4b8d-9d51-0a1b2c3d4e5f").is_ok());
        assert!(check_tab_id("").is_err());
        assert!(check_tab_id("a b").is_err());
        assert!(check_tab_id("a/b").is_err());
        assert!(check_tab_id(&"a".repeat(65)).is_err());
    }

    #[test]
    fn roles_parse_and_anything_else_is_refused() {
        assert_eq!(Role::parse("owner"), Ok(Role::Owner));
        assert_eq!(Role::parse("agent"), Ok(Role::Agent));
        assert_eq!(Role::parse("Owner"), Err("invalid_role".to_string()));
        assert_eq!(Role::parse(""), Err("invalid_role".to_string()));
    }

    #[test]
    fn an_env_key_needs_a_valid_role_and_project() {
        assert_eq!(
            EnvKey::new("proj-1", "owner"),
            Ok(key("proj-1", Role::Owner))
        );
        assert_eq!(
            EnvKey::new("proj-1", "root"),
            Err("invalid_role".to_string())
        );
        assert_eq!(
            EnvKey::new("../x", "owner"),
            Err("invalid_project".to_string())
        );
    }

    #[test]
    fn project_ids_that_could_leave_their_directory_are_refused() {
        for bad in [
            "", "..", "a/b", "a\\b", "..\\x", "a..b", ".hidden", "trail.", "c:", "a*b", "a\0b",
            "con", "NUL", "com1", "lpt9.txt", " x", "x ",
        ] {
            assert!(check_project(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(check_project(&"a".repeat(129)).is_err());
        for good in [
            "proj",
            "my-project_2",
            "3f2a9c1e-77aa-4b8d-9d51-0a1b2c3d4e5f",
            "a.b",
            "console",
        ] {
            assert!(check_project(good).is_ok(), "{good:?} should be accepted");
        }
    }

    #[test]
    fn the_data_dir_is_base_nucleos_browser_project_role() {
        let base = Path::new("base");
        let expected: PathBuf = ["base", "nucleos", "browser", "proj", "owner"]
            .iter()
            .collect();
        assert_eq!(data_dir(base, &key("proj", Role::Owner)), expected);
        assert_ne!(
            data_dir(base, &key("proj", Role::Owner)),
            data_dir(base, &key("proj", Role::Agent))
        );
        assert_ne!(
            data_dir(base, &key("a", Role::Owner)),
            data_dir(base, &key("b", Role::Owner))
        );
    }

    #[test]
    fn browser_args_restore_the_defaults_and_append_extras_in_order() {
        assert_eq!(
            browser_args(&[]),
            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"
        );
        assert_eq!(
            browser_args(&["--a=1", "--b"]),
            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --a=1 --b"
        );
        assert_eq!(browser_args(&["--a=1"]), browser_args(&["--a=1"]));
    }

    #[test]
    fn owner_env_with_cdp_has_a_port_and_no_proxy_for_projects_and_no_project() {
        for k in [key("p1", Role::Owner), EnvKey::none(Role::Owner)] {
            let env = owner_env(data_dir(Path::new("base"), &k), Some(9333));
            assert_eq!(env.cdp_port, Some(9333));
            assert_eq!(env.proxy_addr, None);
            assert_eq!(env.generation, 0);
            assert_eq!(
                env.args,
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
                 --remote-debugging-port=9333 --remote-allow-origins=http://127.0.0.1:1"
            );
            assert!(!env.args.contains("proxy"));
            assert!(!env.args.contains("keepalive"));
        }
    }

    #[test]
    fn owner_env_without_cdp_is_the_plain_default() {
        let env = owner_env(PathBuf::from("d"), None);
        assert_eq!(env.cdp_port, None);
        assert_eq!(env.args, browser_args(&[]));
    }

    #[test]
    fn owner_cdp_is_a_windows_only_feature() {
        assert_eq!(OWNER_CDP, cfg!(windows));
    }

    /// Off Windows the agent webview ignores the proxy and data-directory arguments, so the agent
    /// environment must answer "unsupported" instead of claiming isolation.
    #[test]
    fn the_agent_env_is_a_windows_only_feature() {
        assert_eq!(AGENT_ENV_SUPPORTED, cfg!(windows));
        assert_eq!(AGENT_ENV_UNSUPPORTED, "agent_env_unsupported_platform");
    }

    #[test]
    fn bounds_must_be_finite_with_a_positive_size() {
        let b = |x, y, width, height| Bounds {
            x,
            y,
            width,
            height,
        };
        assert!(b(0.0, 0.0, 10.0, 10.0).validate().is_ok());
        assert!(b(-5.0, -5.0, 10.0, 10.0).validate().is_ok());
        assert!(b(0.0, 0.0, 0.0, 10.0).validate().is_err());
        assert!(b(0.0, 0.0, 10.0, 0.0).validate().is_err());
        assert!(b(0.0, 0.0, -1.0, 10.0).validate().is_err());
        assert!(b(0.0, 0.0, 10.0, -1.0).validate().is_err());
        assert!(b(f64::NAN, 0.0, 10.0, 10.0).validate().is_err());
        assert!(b(0.0, f64::INFINITY, 10.0, 10.0).validate().is_err());
        assert!(b(0.0, 0.0, f64::NAN, 10.0).validate().is_err());
        assert!(b(0.0, 0.0, 10.0, f64::INFINITY).validate().is_err());
    }

    #[test]
    fn bounds_deserialise_from_the_json_the_shell_sends() {
        let b: Bounds =
            serde_json::from_str(r#"{"x":1.5,"y":2,"width":300,"height":200}"#).unwrap();
        assert_eq!(
            b,
            Bounds {
                x: 1.5,
                y: 2.0,
                width: 300.0,
                height: 200.0
            }
        );
    }

    #[test]
    fn navigation_allows_the_web_and_about_blank_only() {
        assert!(navigation_allowed(&url("https://example.com/"), None));
        assert!(navigation_allowed(&url("http://example.com:8080/x"), None));
        assert!(navigation_allowed(&url("about:blank"), None));
        assert!(navigation_allowed(&url("about:blank#popup"), None));
        assert!(!navigation_allowed(&url("about:srcdoc"), None));
        assert!(!navigation_allowed(
            &url("file:///c:/windows/win.ini"),
            None
        ));
        assert!(!navigation_allowed(&url("tauri://localhost/"), None));
        assert!(!navigation_allowed(&url("javascript:alert(1)"), None));
        assert!(!navigation_allowed(&url("data:text/html,hi"), None));
        assert!(!navigation_allowed(&url("ipc://localhost/x"), None));
    }

    #[test]
    fn frames_may_not_load_the_app_but_keep_everyday_content() {
        let dev = url("http://localhost:1420/");
        assert!(frame_navigation_allowed("https://example.com/embed", None));
        assert!(frame_navigation_allowed("about:blank", None));
        assert!(frame_navigation_allowed("about:srcdoc", None));
        assert!(frame_navigation_allowed(
            "blob:https://example.com/abc",
            None
        ));
        assert!(frame_navigation_allowed("data:text/html,hi", None));
        assert!(!frame_navigation_allowed("not a url", None));
        assert!(!frame_navigation_allowed("", None));
        assert!(!frame_navigation_allowed("http://tauri.localhost/", None));
        assert!(!frame_navigation_allowed("https://ipc.localhost/x", None));
        assert!(!frame_navigation_allowed(
            "file:///c:/windows/win.ini",
            None
        ));
        assert!(!frame_navigation_allowed(
            "http://localhost:1420/",
            Some(&dev)
        ));
        assert!(frame_navigation_allowed(
            "http://localhost:3000/",
            Some(&dev)
        ));
    }

    #[test]
    fn agent_tabs_never_reach_loopback_but_user_tabs_may() {
        for raw in [
            "http://127.0.0.1:8080/",
            "http://127.1.2.3/",
            "http://2130706433/",
            "http://[::1]:3000/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0/",
            "http://localhost:3000/",
            "http://LOCALHOST./",
            "http://foo.localhost/",
        ] {
            assert!(!navigation_allowed_for(&url(raw), None, true), "{raw}");
        }
        for raw in [
            "http://127.0.0.1:8080/",
            "http://[::1]:3000/",
            "http://localhost:3000/",
        ] {
            assert!(navigation_allowed_for(&url(raw), None, false), "{raw}");
        }
        for raw in ["https://example.com/", "http://8.8.8.8/", "about:blank"] {
            assert!(navigation_allowed_for(&url(raw), None, true), "{raw}");
        }
    }

    #[test]
    fn navigation_never_reaches_the_apps_own_origins() {
        assert!(!navigation_allowed(&url("http://tauri.localhost/"), None));
        assert!(!navigation_allowed(&url("https://tauri.localhost/x"), None));
        assert!(!navigation_allowed(&url("http://ipc.localhost/"), None));
        assert!(!navigation_allowed(&url("http://tauri.localhost./"), None));
        // A dev server of the owner's is fine; the app's own devUrl is not.
        let dev = url("http://localhost:1420/");
        assert!(navigation_allowed(
            &url("http://localhost:3000/"),
            Some(&dev)
        ));
        assert!(navigation_allowed(&url("http://localhost:3000/"), None));
        assert!(!navigation_allowed(
            &url("http://localhost:1420/x?y=1"),
            Some(&dev)
        ));
        assert!(navigation_allowed(
            &url("https://localhost:1420/"),
            Some(&dev)
        ));
    }

    #[test]
    fn plan_show_shows_exactly_the_target() {
        let tabs = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(
            plan_show(&tabs, Some("b")),
            ShowPlan {
                visibility: vec![
                    ("a".to_string(), false),
                    ("b".to_string(), true),
                    ("c".to_string(), false)
                ],
                error: None,
            }
        );
        let none = plan_show(&tabs, None);
        assert!(none.visibility.iter().all(|(_, v)| !v));
        assert_eq!(none.error, None);
        assert_eq!(
            plan_show(&[], None),
            ShowPlan {
                visibility: vec![],
                error: None
            }
        );
    }

    #[test]
    fn plan_show_of_an_unknown_target_still_hides_every_tab() {
        let tabs = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            plan_show(&tabs, Some("z")),
            ShowPlan {
                visibility: vec![("a".to_string(), false), ("b".to_string(), false)],
                error: Some("unknown_tab".to_string()),
            }
        );
    }

    #[test]
    fn process_failures_are_named() {
        assert_eq!(process_failed_kind(0), "browser_process_exited");
        assert_eq!(process_failed_kind(1), "render_process_exited");
        assert_eq!(process_failed_kind(2), "render_process_unresponsive");
        assert_eq!(process_failed_kind(6), "gpu_process_exited");
        assert_eq!(process_failed_kind(99), "unknown_process_exited");
    }

    #[test]
    fn a_missing_runtime_is_recognised_from_the_error_text() {
        assert!(looks_like_runtime_missing(
            "WebView2Error(HRESULT(0x80070002))"
        ));
        assert!(looks_like_runtime_missing("WebView2 Runtime not found"));
        assert!(!looks_like_runtime_missing(
            "a webview with label `x` already exists"
        ));
        assert!(!looks_like_runtime_missing(""));
    }

    #[test]
    fn registry_fixes_an_envs_args_at_first_creation() {
        let mut reg = Registry::default();
        let k = key("p", Role::Owner);
        let first = reg.ensure_env(&k, || env("--first"));
        let second = reg.ensure_env(&k, || env("--second"));
        assert_eq!(first, env("--first"));
        assert_eq!(second, env("--first"));
        let other = reg.ensure_env(&key("p", Role::Agent), || env("--other"));
        assert_eq!(other, env("--other"));
    }

    #[test]
    fn registry_tracks_tabs_against_their_env() {
        let mut reg = Registry::default();
        let k = key("p", Role::Owner);
        assert_eq!(
            reg.reserve_tab("t1", k.clone()),
            Err("unknown_env".to_string())
        );
        reg.ensure_env(&k, || env("--x"));
        assert_eq!(reg.reserve_tab("t1", k.clone()), Ok(()));
        assert_eq!(reg.finish_tab("t1"), Ok(()));
        assert_eq!(
            reg.reserve_tab("t1", k.clone()),
            Err("tab_exists".to_string())
        );
        assert!(reg.has_tab("t1"));
        assert_eq!(reg.env_of("t1"), Some(&k));
        assert!(!reg.has_tab("t2"));
        assert_eq!(reg.remove_tab("t1"), Some(k.clone()));
        assert_eq!(reg.remove_tab("t1"), None);
        assert!(!reg.has_tab("t1"));
        // The env outlives its tabs, so its arguments stay fixed for the next tab.
        assert_eq!(reg.ensure_env(&k, || env("--y")), env("--x"));
        assert_eq!(reg.reserve_tab("t1", k), Ok(()));
    }

    fn registry_with_env() -> (Registry, EnvKey) {
        let mut reg = Registry::default();
        let k = key("p", Role::Owner);
        reg.ensure_env(&k, || env("--x"));
        (reg, k)
    }

    #[test]
    fn remove_env_forgets_the_env_and_blocks_new_reservations() {
        let (mut reg, k) = registry_with_env();
        reg.remove_env(&k);
        assert_eq!(reg.env(&k), None);
        assert_eq!(reg.reserve_tab("t1", k), Err("unknown_env".to_string()));
    }

    #[test]
    fn a_rebuild_cancels_tabs_still_being_built() {
        let (mut reg, k) = registry_with_env();
        reg.reserve_tab("live", k.clone()).unwrap();
        reg.finish_tab("live").unwrap();
        reg.reserve_tab("building", k.clone()).unwrap();
        let mut ids = reg.tabs_and_creating_of(&k);
        ids.sort();
        assert_eq!(ids, vec!["building", "live"]);
        for id in ids {
            reg.remove_tab(&id);
        }
        // The build that was in flight can no longer become a live tab.
        assert_eq!(reg.finish_tab("building"), Err("unknown_tab".to_string()));
        assert!(!reg.has_tab("live"));
    }

    #[test]
    fn keepalive_labels_of_any_generation_are_not_tab_ids() {
        let label = keepalive_label_for("p", 3).unwrap();
        assert_eq!(
            closed_tab_ids(std::slice::from_ref(&label)),
            Vec::<String>::new()
        );
        let id = tab_id_of_label(&label).unwrap();
        assert_eq!(check_tab_id(id), Err("invalid_tab_id".to_string()));
    }

    #[test]
    fn a_reserved_tab_is_not_live_until_finished() {
        let (mut reg, k) = registry_with_env();
        assert_eq!(reg.reserve_tab("t1", k.clone()), Ok(()));
        assert!(!reg.has_tab("t1"));
        assert_eq!(reg.finish_tab("t1"), Ok(()));
        assert!(reg.has_tab("t1"));
        assert_eq!(reg.env_of("t1"), Some(&k));
    }

    #[test]
    fn a_duplicate_reservation_is_tab_exists() {
        let (mut reg, k) = registry_with_env();
        assert_eq!(reg.reserve_tab("t1", k.clone()), Ok(()));
        assert_eq!(
            reg.reserve_tab("t1", k.clone()),
            Err("tab_exists".to_string())
        );
        // A different id is unaffected.
        assert_eq!(reg.reserve_tab("t2", k), Ok(()));
    }

    #[test]
    fn closing_a_tab_while_it_is_created_cancels_the_creation() {
        let (mut reg, k) = registry_with_env();
        assert_eq!(reg.reserve_tab("t1", k), Ok(()));
        assert_eq!(reg.remove_tab("t1"), None);
        assert_eq!(reg.finish_tab("t1"), Err("unknown_tab".to_string()));
        assert!(!reg.has_tab("t1"));
        // The reservation is gone: the id can be created again.
        let k = key("p", Role::Owner);
        assert_eq!(reg.reserve_tab("t1", k), Ok(()));
    }

    #[test]
    fn a_released_reservation_frees_the_id() {
        let (mut reg, k) = registry_with_env();
        assert_eq!(reg.reserve_tab("t1", k.clone()), Ok(()));
        reg.release_tab("t1");
        assert!(!reg.has_tab("t1"));
        assert_eq!(reg.finish_tab("t1"), Err("unknown_tab".to_string()));
        assert_eq!(reg.reserve_tab("t1", k), Ok(()));
        // Releasing a live tab does not drop it.
        assert_eq!(reg.finish_tab("t1"), Ok(()));
        reg.release_tab("t1");
        assert!(reg.has_tab("t1"));
    }

    #[test]
    fn tab_state_serialises_with_the_contracts_camel_case_names() {
        let mut info = TabInfo::new("https://example.com/");
        info.title = "Example".to_string();
        info.loading = true;
        let json = serde_json::to_value(info.to_state("t1", true, false)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "tabId": "t1",
                "url": "https://example.com/",
                "title": "Example",
                "loading": true,
                "canGoBack": true,
                "canGoForward": false,
                "secure": true,
            })
        );
        let plain = TabInfo::new("http://example.com/").to_state("t2", false, false);
        assert!(!plain.secure);
        assert!(!plain.loading);
    }

    #[test]
    fn new_window_serialises_with_the_contracts_names() {
        let json = serde_json::to_value(NewWindow {
            from_tab_id: "t1".to_string(),
            url: "https://a.b/".to_string(),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({"fromTabId": "t1", "url": "https://a.b/"})
        );
    }

    #[test]
    fn a_failed_build_retires_only_the_generation_it_built_against() {
        let none = EnvKey::none(Role::Agent);
        let mut reg = Registry::default();
        reg.ensure_env(&none, || EnvInfo {
            generation: 3,
            ..env("a")
        });

        // Closed while being built: the close only flags the reservation, the creator releases it.
        reg.reserve_tab("t1", none.clone()).unwrap();
        assert_eq!(reg.remove_tab("t1"), None);
        assert!(
            !should_retire_none_agent_of(&reg, &none, Some(3)),
            "creating"
        );
        assert!(reg.finish_tab("t1").is_err());
        reg.release_tab("t1");
        assert!(should_retire_none_agent_of(&reg, &none, Some(3)));
        assert!(should_retire_none_agent_of(&reg, &none, None));
        // A rebuild replaced the environment meanwhile: the old creator must not retire it.
        assert!(!should_retire_none_agent_of(&reg, &none, Some(2)));

        let owner = EnvKey::none(Role::Owner);
        reg.ensure_env(&owner, || env("o"));
        assert!(!should_retire_none_agent_of(&reg, &owner, Some(0)));
        assert!(!should_retire_none_agent_of(&reg, &owner, None));
    }

    #[test]
    fn tombstones_are_recognised_and_never_taken_for_a_generation() {
        for name in ["agent", "agent-7"] {
            let tomb = tombstone_name(name, 4242, 9);
            assert!(!tomb.starts_with("agent"), "{tomb}");
            assert!(is_none_agent_tombstone(&tomb), "{tomb}");
            assert_eq!(agent_generation_of(&tomb), None, "{tomb}");
        }
        assert_eq!(tombstone_name("agent-1", 12, 3), "dead-12-3.agent-1");

        for name in [
            "agent",
            "agent-1",
            "owner",
            "dead-1-2.owner",
            "dead-x-2.agent",
            "dead-1-.agent",
            "dead-1.agent",
            "dead-1-2agent",
            "dead-1-2.agent-x",
        ] {
            assert!(!is_none_agent_tombstone(name), "{name}");
        }

        // The sweep's stale list never contains a tombstone, so it is never renamed again.
        let names = labels(&["agent", "dead-5-0.agent-1", "owner"]);
        assert_eq!(stale_none_agent_dirs(&names, None), labels(&["agent"]));
    }
}
