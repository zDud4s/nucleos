//! The owner tabs a person lends to the agent: bindings, on-demand leases, and the pause.
//!
//! Everything here is in memory and owned by the embedded [`Registry`]. A **binding** says "this tab
//! of the owner's browser is lent to this conversation / tree"; a **lease** is the short-lived sidecar
//! session the agent holds while it works on that tab. Neither survives a daemon restart, which is
//! the point: the shell re-binds on its next poll, and a lent tab must never outlive the person's
//! intent.
//!
//! Rules kept here (spec `2026-11-18-agente-nas-abas-do-dono-design` §2, §3, §7):
//! - one lease per tab, also between the nodes of one tree (`tab_busy`);
//! - a lease idles out after [`LEASE_IDLE`]; expiry is lazy (checked on access), with no reaper;
//! - **pause marks the tab human BEFORE the sidecar is told to detach**, so a command that races the
//!   detach is refused with `owner_has_control` instead of reaching a page the person has taken back;
//! - the daemon is the source of truth for all of it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Serialize;

use super::embedded::Registry;

/// How long a lease may sit unused before the next access drops it. Matches the sidecar's own idle
/// timeout, after which its session id answers 404.
pub const LEASE_IDLE: Duration = Duration::from_secs(30);

/// Who a tab is lent to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Holder {
    Chat(String),
    Tree(String),
}

/// Who is asking, resolved from the MCP session by `owner_tabs_routes::resolve_caller`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    Chat { chat_id: String },
    Node { tree_id: String, node_id: String },
}

impl Caller {
    pub fn holder(&self) -> Holder {
        match self {
            Caller::Chat { chat_id } => Holder::Chat(chat_id.clone()),
            Caller::Node { tree_id, .. } => Holder::Tree(tree_id.clone()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub tab: String,
    /// The registration key the tab's shell registered under ([`super::NO_PROJECT_KEY`] for none).
    pub project: String,
    pub holder: Holder,
    pub target_id: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct Lease {
    pub session_id: String,
    pub cdp_http: String,
    pub caller: Caller,
    pub site: String,
    pub last_used: std::time::Instant,
}

#[derive(Default)]
pub struct TabsState {
    bindings: HashMap<String, Binding>,
    leases: HashMap<String, Lease>,
    /// Tabs the person has taken back (Retomar). Cleared by Devolver.
    paused: HashSet<String>,
    /// Tabs with an attach in flight, so a second caller gets `tab_busy` instead of a second lease.
    attaching: HashSet<String>,
}

impl TabsState {
    /// Drops every binding `gone` selects, with its lease, pause mark and attach guard.
    pub fn drop_where<F: Fn(&Binding) -> bool>(&mut self, gone: F) {
        let tabs: Vec<String> = self
            .bindings
            .values()
            .filter(|binding| gone(binding))
            .map(|binding| binding.tab.clone())
            .collect();
        for tab in tabs {
            self.forget(&tab);
        }
    }

    fn forget(&mut self, tab: &str) -> Option<Lease> {
        self.bindings.remove(tab);
        self.paused.remove(tab);
        self.attaching.remove(tab);
        self.leases.remove(tab)
    }
}

/// Why a tab command was refused. The routes map each to its wire shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabError {
    /// No such binding for this caller (also: a tab bound to somebody else — no leak), or the page
    /// behind it is gone.
    TabGone,
    /// Another caller holds the lease, or an attach is in flight.
    TabBusy,
    /// The person took the tab back.
    OwnerHasControl,
    BadTab,
}

/// The state of a tab as the UI and the agent see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TabState {
    Idle,
    Leased,
    /// Leased by somebody else than the asker.
    Busy,
    Human,
}

#[derive(Debug, Clone, Serialize)]
pub struct TabView {
    pub tab: String,
    pub project: String,
    pub conversation_id: Option<String>,
    pub tree_id: Option<String>,
    pub title: String,
    pub url: String,
    pub site: String,
    pub state: TabState,
}

/// What [`Registry::claim_tab`] decided.
#[derive(Debug)]
pub enum Claim {
    /// The caller already holds a live lease: use this sidecar session.
    Ready { session_id: String },
    /// Attach now. The attach guard is held until `finish_attach` / `fail_attach`.
    NeedAttach { binding: Binding },
}

/// `[A-Za-z0-9_-]{1,64}`.
pub fn valid_tab(tab: &str) -> bool {
    !tab.is_empty()
        && tab.len() <= 64
        && tab
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_default()
}

impl Registry {
    /// Binds (or re-binds) a tab. Returns the lease the change invalidated, to be detached.
    pub fn bind_tab(
        &self,
        tab: &str,
        project: &str,
        holder: Holder,
        target_id: &str,
        url: &str,
    ) -> Result<Option<Lease>, TabError> {
        if !valid_tab(tab) {
            return Err(TabError::BadTab);
        }
        let mut inner = self.lock();
        let tabs = &mut inner.tabs;
        let stale = match tabs.bindings.get(tab) {
            Some(old) if old.holder != holder || old.target_id != target_id => {
                tabs.paused.remove(tab);
                tabs.leases.remove(tab)
            }
            _ => None,
        };
        tabs.bindings.insert(
            tab.to_owned(),
            Binding {
                tab: tab.to_owned(),
                project: project.to_owned(),
                holder,
                target_id: target_id.to_owned(),
                url: url.to_owned(),
            },
        );
        Ok(stale)
    }

    /// Removes a binding. Returns its lease, to be detached.
    pub fn unbind_tab(&self, tab: &str) -> Option<Lease> {
        self.lock().tabs.forget(tab)
    }

    pub fn binding_of(&self, tab: &str) -> Option<Binding> {
        self.lock().tabs.bindings.get(tab).cloned()
    }

    /// Every distinct holder with a binding, for the lazy "is it still alive" check.
    pub fn bound_holders(&self) -> Vec<Holder> {
        let inner = self.lock();
        let set: HashSet<&Holder> = inner.tabs.bindings.values().map(|b| &b.holder).collect();
        set.into_iter().cloned().collect()
    }

    /// Drops every binding of a holder that ended (chat archived, tree finished). Returns the leases
    /// to detach.
    pub fn drop_holder(&self, holder: &Holder) -> Vec<Lease> {
        let mut inner = self.lock();
        let tabs: Vec<String> = inner
            .tabs
            .bindings
            .values()
            .filter(|binding| &binding.holder == holder)
            .map(|binding| binding.tab.clone())
            .collect();
        tabs.iter()
            .filter_map(|tab| inner.tabs.forget(tab))
            .collect()
    }

    /// The tabs for the UI (`asker` None) or for one caller (`Some`): only its own holder's.
    pub fn tab_views(&self, asker: Option<&Caller>) -> Vec<TabView> {
        let now = self.now();
        let inner = self.lock();
        let mut out: Vec<TabView> = inner
            .tabs
            .bindings
            .values()
            .filter(|binding| asker.is_none_or(|caller| binding.holder == caller.holder()))
            .map(|binding| {
                let live =
                    inner.tabs.leases.get(&binding.tab).filter(|lease| {
                        now.saturating_duration_since(lease.last_used) < LEASE_IDLE
                    });
                let state = if inner.tabs.paused.contains(&binding.tab) {
                    TabState::Human
                } else if let Some(lease) = live {
                    match asker {
                        Some(caller) if &lease.caller != caller => TabState::Busy,
                        _ => TabState::Leased,
                    }
                } else if inner.tabs.attaching.contains(&binding.tab) {
                    TabState::Busy
                } else {
                    TabState::Idle
                };
                let host = host_of(&binding.url);
                let (conversation_id, tree_id) = match &binding.holder {
                    Holder::Chat(id) => (Some(id.clone()), None),
                    Holder::Tree(id) => (None, Some(id.clone())),
                };
                TabView {
                    tab: binding.tab.clone(),
                    project: binding.project.clone(),
                    conversation_id,
                    tree_id,
                    title: host.clone(),
                    url: binding.url.clone(),
                    site: live
                        .map(|lease| lease.site.clone())
                        .filter(|site| !site.is_empty())
                        .unwrap_or(host),
                    state,
                }
            })
            .collect();
        out.sort_by(|a, b| a.tab.cmp(&b.tab));
        out
    }

    /// Retomar. Marks the tab human FIRST and only then hands back the lease to detach.
    pub fn pause_tab(&self, tab: &str) -> Result<Option<Lease>, TabError> {
        let mut inner = self.lock();
        if !inner.tabs.bindings.contains_key(tab) {
            return Err(TabError::TabGone);
        }
        inner.tabs.paused.insert(tab.to_owned());
        Ok(inner.tabs.leases.remove(tab))
    }

    /// Devolver. The binding was kept, so the agent's next command leases again.
    pub fn resume_tab(&self, tab: &str) -> Result<(), TabError> {
        let mut inner = self.lock();
        if !inner.tabs.bindings.contains_key(tab) {
            return Err(TabError::TabGone);
        }
        inner.tabs.paused.remove(tab);
        Ok(())
    }

    /// Decides what a command on `tab` by `caller` needs. The second value is an expired lease to
    /// detach best-effort.
    pub fn claim_tab(
        &self,
        tab: &str,
        caller: &Caller,
    ) -> (Result<Claim, TabError>, Option<Lease>) {
        let now = self.now();
        let mut inner = self.lock();
        let tabs = &mut inner.tabs;
        let Some(binding) = tabs.bindings.get(tab).cloned() else {
            return (Err(TabError::TabGone), None);
        };
        if binding.holder != caller.holder() {
            return (Err(TabError::TabGone), None);
        }
        if tabs.paused.contains(tab) {
            return (Err(TabError::OwnerHasControl), None);
        }
        let expired = match tabs.leases.get(tab) {
            Some(lease) if now.saturating_duration_since(lease.last_used) >= LEASE_IDLE => {
                tabs.leases.remove(tab)
            }
            _ => None,
        };
        if let Some(lease) = tabs.leases.get_mut(tab) {
            if &lease.caller != caller {
                return (Err(TabError::TabBusy), expired);
            }
            lease.last_used = now;
            return (
                Ok(Claim::Ready {
                    session_id: lease.session_id.clone(),
                }),
                expired,
            );
        }
        if !tabs.attaching.insert(tab.to_owned()) {
            return (Err(TabError::TabBusy), expired);
        }
        (Ok(Claim::NeedAttach { binding }), expired)
    }

    /// Records a finished attach. `false` when the tab was unbound or paused meanwhile: the caller
    /// must detach `session_id` at once.
    pub fn finish_attach(
        &self,
        tab: &str,
        caller: &Caller,
        session_id: &str,
        cdp_http: &str,
        site: &str,
    ) -> bool {
        let now = self.now();
        let mut inner = self.lock();
        let tabs = &mut inner.tabs;
        tabs.attaching.remove(tab);
        if !tabs.bindings.contains_key(tab) || tabs.paused.contains(tab) {
            return false;
        }
        tabs.leases.insert(
            tab.to_owned(),
            Lease {
                session_id: session_id.to_owned(),
                cdp_http: cdp_http.to_owned(),
                caller: caller.clone(),
                site: site.to_owned(),
                last_used: now,
            },
        );
        true
    }

    pub fn fail_attach(&self, tab: &str) {
        self.lock().tabs.attaching.remove(tab);
    }

    /// Refreshes the idle clock after a successful command.
    pub fn touch_lease(&self, tab: &str) {
        let now = self.now();
        if let Some(lease) = self.lock().tabs.leases.get_mut(tab) {
            lease.last_used = now;
        }
    }

    /// Forgets a lease the sidecar no longer knows (404), only if it is still `session_id`.
    pub fn drop_lease(&self, tab: &str, session_id: &str) {
        let mut inner = self.lock();
        if inner
            .tabs
            .leases
            .get(tab)
            .is_some_and(|lease| lease.session_id == session_id)
        {
            inner.tabs.leases.remove(tab);
        }
    }

    /// The lease of a tab, if any (for the close verb, which detaches).
    pub fn lease_of(&self, tab: &str) -> Option<Lease> {
        self.lock().tabs.leases.get(tab).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    fn registry() -> (Registry, Arc<Mutex<Instant>>) {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clock = now.clone();
        let registry = Registry::with_timing(
            Arc::new(move || *clock.lock().unwrap()),
            Duration::from_secs(30),
            Duration::from_secs(10),
            Duration::from_secs(5),
        );
        (registry, now)
    }

    fn chat(id: &str) -> Caller {
        Caller::Chat {
            chat_id: id.to_owned(),
        }
    }

    fn node(tree: &str, node: &str) -> Caller {
        Caller::Node {
            tree_id: tree.to_owned(),
            node_id: node.to_owned(),
        }
    }

    fn bind(registry: &Registry, tab: &str, holder: Holder) {
        registry
            .bind_tab(tab, "p", holder, "T1", "https://example.com/a")
            .unwrap();
    }

    fn lease(registry: &Registry, tab: &str, caller: &Caller) {
        let (claim, _) = registry.claim_tab(tab, caller);
        assert!(matches!(claim, Ok(Claim::NeedAttach { .. })));
        assert!(registry.finish_attach(tab, caller, "s1", "http://127.0.0.1:1", "example.com"));
    }

    #[test]
    fn tab_names_are_checked() {
        assert!(valid_tab("a-B_9"));
        assert!(!valid_tab(""));
        assert!(!valid_tab("a/b"));
        assert!(!valid_tab(&"x".repeat(65)));
        let (registry, _) = registry();
        assert_eq!(
            registry
                .bind_tab("a b", "p", Holder::Chat("c".into()), "T", "u")
                .unwrap_err(),
            TabError::BadTab
        );
    }

    #[test]
    fn a_tab_bound_to_somebody_else_is_gone_for_the_asker() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        let (claim, _) = registry.claim_tab("t1", &chat("c2"));
        assert_eq!(claim.unwrap_err(), TabError::TabGone);
        assert!(registry.tab_views(Some(&chat("c2"))).is_empty());
        assert_eq!(registry.tab_views(Some(&chat("c1"))).len(), 1);
    }

    #[test]
    fn the_first_command_leases_and_the_second_reuses() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        let (claim, _) = registry.claim_tab("t1", &chat("c1"));
        assert!(matches!(claim, Ok(Claim::Ready { session_id }) if session_id == "s1"));
        let view = &registry.tab_views(Some(&chat("c1")))[0];
        assert_eq!(view.state, TabState::Leased);
        assert_eq!(view.site, "example.com");
    }

    #[test]
    fn one_lease_per_tab_also_between_tree_nodes() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Tree("tr".into()));
        lease(&registry, "t1", &node("tr", "n1"));
        let (claim, _) = registry.claim_tab("t1", &node("tr", "n2"));
        assert_eq!(claim.unwrap_err(), TabError::TabBusy);
        assert_eq!(
            registry.tab_views(Some(&node("tr", "n2")))[0].state,
            TabState::Busy
        );
    }

    #[test]
    fn an_attach_in_flight_blocks_a_second_caller() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Tree("tr".into()));
        let (first, _) = registry.claim_tab("t1", &node("tr", "n1"));
        assert!(matches!(first, Ok(Claim::NeedAttach { .. })));
        let (second, _) = registry.claim_tab("t1", &node("tr", "n2"));
        assert_eq!(second.unwrap_err(), TabError::TabBusy);
        registry.fail_attach("t1");
        let (third, _) = registry.claim_tab("t1", &node("tr", "n2"));
        assert!(matches!(third, Ok(Claim::NeedAttach { .. })));
    }

    #[test]
    fn an_idle_lease_expires_and_is_handed_back_for_detach() {
        let (registry, now) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        *now.lock().unwrap() += LEASE_IDLE;
        let (claim, expired) = registry.claim_tab("t1", &chat("c1"));
        assert!(matches!(claim, Ok(Claim::NeedAttach { .. })));
        assert_eq!(expired.unwrap().session_id, "s1");
    }

    #[test]
    fn touching_keeps_a_lease_alive() {
        let (registry, now) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        *now.lock().unwrap() += LEASE_IDLE - Duration::from_secs(1);
        registry.touch_lease("t1");
        *now.lock().unwrap() += LEASE_IDLE - Duration::from_secs(1);
        let (claim, expired) = registry.claim_tab("t1", &chat("c1"));
        assert!(matches!(claim, Ok(Claim::Ready { .. })));
        assert!(expired.is_none());
    }

    #[test]
    fn pause_marks_human_before_the_detach_and_commands_are_refused() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        let detached = registry.pause_tab("t1").unwrap();
        assert_eq!(detached.unwrap().session_id, "s1");
        // The mark is already set when the caller gets the lease to detach.
        let (claim, _) = registry.claim_tab("t1", &chat("c1"));
        assert_eq!(claim.unwrap_err(), TabError::OwnerHasControl);
        assert_eq!(registry.tab_views(None)[0].state, TabState::Human);
        registry.resume_tab("t1").unwrap();
        assert!(registry.binding_of("t1").is_some());
        let (claim, _) = registry.claim_tab("t1", &chat("c1"));
        assert!(matches!(claim, Ok(Claim::NeedAttach { .. })));
    }

    #[test]
    fn an_attach_finishing_after_a_pause_is_not_recorded() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        let (claim, _) = registry.claim_tab("t1", &chat("c1"));
        assert!(matches!(claim, Ok(Claim::NeedAttach { .. })));
        registry.pause_tab("t1").unwrap();
        assert!(!registry.finish_attach("t1", &chat("c1"), "s1", "cdp", "x"));
        assert!(registry.lease_of("t1").is_none());
    }

    #[test]
    fn unbinding_and_ended_holders_drop_the_lease() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        bind(&registry, "t2", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        assert_eq!(registry.unbind_tab("t1").unwrap().session_id, "s1");
        assert!(registry.binding_of("t1").is_none());
        assert_eq!(registry.bound_holders(), vec![Holder::Chat("c1".into())]);
        assert!(registry.drop_holder(&Holder::Chat("c1".into())).is_empty());
        assert!(registry.binding_of("t2").is_none());
    }

    #[test]
    fn rebinding_to_another_holder_drops_the_old_lease() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        let stale = registry
            .bind_tab("t1", "p", Holder::Chat("c2".into()), "T1", "u")
            .unwrap();
        assert_eq!(stale.unwrap().session_id, "s1");
        let (claim, _) = registry.claim_tab("t1", &chat("c1"));
        assert_eq!(claim.unwrap_err(), TabError::TabGone);
    }

    #[test]
    fn drop_where_clears_every_trace() {
        let (registry, _) = registry();
        bind(&registry, "t1", Holder::Chat("c1".into()));
        lease(&registry, "t1", &chat("c1"));
        registry.lock().tabs.drop_where(|b| b.project == "p");
        assert!(registry.binding_of("t1").is_none());
        assert!(registry.lease_of("t1").is_none());
    }
}
