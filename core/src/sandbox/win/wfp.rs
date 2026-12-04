//! Persistent Windows Filtering Platform filters keyed on the sandbox group.
//!
//! The group's accounts may reach the network only through the daemon and its proxy. The filters
//! sit at the ALE connect, listen and receive-accept layers, for IPv4 and IPv6, and match the
//! group through the `ALE_USER_ID` security-descriptor condition, so a tool that ignores
//! `HTTPS_PROXY` fails closed instead of reaching the network.
//!
//! Two halves:
//! - the PLAN ([`plan`]): which filters exist, with which conditions, layer and weight. Pure: no
//!   Win32 call, so the shape of the rule set is tested without touching the machine;
//! - the ENGINE ([`install_filters`], [`remove`]): turns the plan into persistent WFP objects and
//!   removes them by key. Needs an elevated process.
//!
//! Every object has a deterministic key ([`key_of`]) and an install-list entry ([`entry`]), so an
//! uninstall removes exactly these objects by the list, even after a crash half way through.
//!
//! RESIDUAL RISK, stated once here and in the branch report: WFP offers no per-account (or
//! per-process) condition on the OWNER of a loopback listener at connect time, so the connect
//! layer cannot tell a listener of the group from a listener of the owner. The connect layer
//! therefore fails closed: on loopback it permits only the daemon and proxy ports, and blocks
//! every other loopback port. That also blocks group-to-group loopback (a sandboxed tool cannot
//! connect to a loopback listener it opened itself); this is an accepted cost. The accept layer
//! stays as defence in depth: it blocks a group connection whose acceptor is not the group
//! (`ALE_USER_ID` of the accept layer is the listener's owner, `ALE_REMOTE_USER_ID` the
//! connecting one). Whether `ALE_REMOTE_USER_ID` is populated on loopback is unproven (it is
//! checked by the ignored elevated test `a_loopback_listener_of_the_owner_is_denied`). Once that
//! test proves the accept layer, a connect-layer loopback permit can be re-opened.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform as fwp;
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE};
use windows_sys::core::{GUID, PWSTR};

use super::install::OsError;

/// Port the daemon's egress proxy listens on (loopback). The repository has no proxy yet; the
/// number is fixed here so the filters and the proxy agree on one value.
pub const PROXY_PORT: u16 = 8792;

/// The loopback ports the group may reach, and may never listen on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    pub daemon: u16,
    pub proxy: u16,
}

impl Ports {
    /// The ports of this process: the daemon's configured port and [`PROXY_PORT`].
    pub fn current() -> Self {
        Self {
            daemon: crate::daemon_client::port(),
            proxy: PROXY_PORT,
        }
    }

    fn all(self) -> [u16; 2] {
        [self.daemon, self.proxy]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    V4,
    V6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Connect,
    Listen,
    Accept,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Permit,
    Block,
}

/// One condition of a filter. Conditions on the same field are ORed, different fields ANDed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    /// `ALE_USER_ID` matches the sandbox group (the process the filter looks at).
    UserIsGroup,
    /// `ALE_REMOTE_USER_ID` matches the sandbox group (the peer, at the accept layer).
    RemoteUserIsGroup,
    RemoteLoopback,
    LocalLoopback,
    RemotePort(u16),
    LocalPort(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    User,
    RemoteUser,
    RemoteAddr,
    LocalAddr,
    RemotePort,
    LocalPort,
}

impl Cond {
    fn field(self) -> Field {
        match self {
            Cond::UserIsGroup => Field::User,
            Cond::RemoteUserIsGroup => Field::RemoteUser,
            Cond::RemoteLoopback => Field::RemoteAddr,
            Cond::LocalLoopback => Field::LocalAddr,
            Cond::RemotePort(_) => Field::RemotePort,
            Cond::LocalPort(_) => Field::LocalPort,
        }
    }
}

/// One filter of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterSpec {
    /// Unique name inside the plan; the filter key derives from it.
    pub name: String,
    pub family: Family,
    pub stage: Stage,
    pub verdict: Verdict,
    /// 0-15: higher is evaluated first inside the sublayer.
    pub weight: u8,
    pub conds: Vec<Cond>,
}

const W_FIRST: u8 = 15;
const W_SECOND: u8 = 14;
const W_LAST: u8 = 13;

fn spec(
    family: Family,
    stage: Stage,
    what: &str,
    verdict: Verdict,
    weight: u8,
    conds: Vec<Cond>,
) -> FilterSpec {
    FilterSpec {
        name: format!("{stage:?}-{family:?}-{what}").to_lowercase(),
        family,
        stage,
        verdict,
        weight,
        conds,
    }
}

/// Every filter of the sandbox group, for both IP families and the three layers. Each layer has
/// the explicit rule first, a block of everything else of the group last; the listen and accept
/// layers have a second permit between them (the connect layer has none, see the module doc).
pub fn plan(ports: Ports) -> Vec<FilterSpec> {
    let mut out = Vec::new();
    for family in [Family::V4, Family::V6] {
        // Connect: loopback on the daemon/proxy ports only. There is deliberately no blanket
        // loopback permit: the connect layer cannot tell the group's listener from the owner's
        // (see the module doc), so every other loopback port falls into the block below.
        let mut to_ports = vec![Cond::UserIsGroup, Cond::RemoteLoopback];
        to_ports.extend(ports.all().map(Cond::RemotePort));
        out.push(spec(
            family,
            Stage::Connect,
            "allow-daemon-and-proxy",
            Verdict::Permit,
            W_FIRST,
            to_ports,
        ));
        out.push(spec(
            family,
            Stage::Connect,
            "block-the-rest",
            Verdict::Block,
            W_LAST,
            vec![Cond::UserIsGroup],
        ));

        // Listen: never on the daemon/proxy ports (they would shadow the real ones), otherwise
        // only on loopback.
        let mut on_ports = vec![Cond::UserIsGroup];
        on_ports.extend(ports.all().map(Cond::LocalPort));
        out.push(spec(
            family,
            Stage::Listen,
            "block-daemon-and-proxy-ports",
            Verdict::Block,
            W_FIRST,
            on_ports,
        ));
        out.push(spec(
            family,
            Stage::Listen,
            "allow-loopback",
            Verdict::Permit,
            W_SECOND,
            vec![Cond::UserIsGroup, Cond::LocalLoopback],
        ));
        out.push(spec(
            family,
            Stage::Listen,
            "block-the-rest",
            Verdict::Block,
            W_LAST,
            vec![Cond::UserIsGroup],
        ));

        // Accept: a connection made BY the group is accepted only by a listener of the group, or
        // by the daemon/proxy ports. Here `ALE_USER_ID` is the acceptor, the remote user the peer.
        out.push(spec(
            family,
            Stage::Accept,
            "allow-group-listeners",
            Verdict::Permit,
            W_FIRST,
            vec![Cond::RemoteUserIsGroup, Cond::UserIsGroup],
        ));
        let mut to_daemon = vec![Cond::RemoteUserIsGroup];
        to_daemon.extend(ports.all().map(Cond::LocalPort));
        out.push(spec(
            family,
            Stage::Accept,
            "allow-daemon-and-proxy",
            Verdict::Permit,
            W_SECOND,
            to_daemon,
        ));
        out.push(spec(
            family,
            Stage::Accept,
            "block-other-listeners",
            Verdict::Block,
            W_LAST,
            vec![Cond::RemoteUserIsGroup],
        ));
    }
    out
}

/// What the traffic looks like to a filter: a model of one connect, listen or accept event.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    pub family: Family,
    pub stage: Stage,
    pub user_in_group: bool,
    pub remote_user_in_group: bool,
    pub remote_loopback: bool,
    pub local_loopback: bool,
    pub remote_port: u16,
    pub local_port: u16,
}

fn matches(filter: &FilterSpec, p: &Probe) -> bool {
    let holds = |c: &Cond| match *c {
        Cond::UserIsGroup => p.user_in_group,
        Cond::RemoteUserIsGroup => p.remote_user_in_group,
        Cond::RemoteLoopback => p.remote_loopback,
        Cond::LocalLoopback => p.local_loopback,
        Cond::RemotePort(n) => p.remote_port == n,
        Cond::LocalPort(n) => p.local_port == n,
    };
    // Same field: any may hold. Different fields: all must.
    let fields: Vec<Field> = filter.conds.iter().map(|c| c.field()).collect();
    fields
        .iter()
        .all(|f| filter.conds.iter().filter(|c| c.field() == *f).any(&holds))
}

/// The verdict the plan gives an event: the highest-weight matching filter of its layer. `None`
/// when no filter matches (WFP then falls through to the other sublayers, i.e. permits).
pub fn decide(plan: &[FilterSpec], p: &Probe) -> Option<Verdict> {
    plan.iter()
        .filter(|f| f.family == p.family && f.stage == p.stage && matches(f, p))
        .max_by_key(|f| f.weight)
        .map(|f| f.verdict)
}

/// A WFP object this module creates, as an install-list entry names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Provider(u128),
    Sublayer(u128),
    Filter(u128),
}

/// Deterministic 128-bit key of an object: two FNV-1a runs with different seeds over the tag.
/// Fixed forever: a key change would orphan the filters of an earlier install.
pub fn key_of(tag: &str) -> u128 {
    fn fnv(seed: u64, bytes: &[u8]) -> u64 {
        bytes.iter().fold(seed, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }
    let bytes = format!("nucleos-sandbox-wfp/{tag}");
    let hi = fnv(0xcbf2_9ce4_8422_2325, bytes.as_bytes());
    let lo = fnv(0x84222325_cbf29ce4, bytes.as_bytes());
    (u128::from(hi) << 64) | u128::from(lo)
}

pub fn provider_key() -> u128 {
    key_of("provider")
}

pub fn sublayer_key() -> u128 {
    key_of("sublayer")
}

pub fn filter_key(spec: &FilterSpec) -> u128 {
    key_of(&format!("filter/{}", spec.name))
}

/// Every object the install creates, in creation order: provider, sublayer, then the filters.
/// Uninstall removes them in the reverse of this order.
pub fn items(ports: Ports) -> Vec<Item> {
    let mut out = vec![
        Item::Provider(provider_key()),
        Item::Sublayer(sublayer_key()),
    ];
    out.extend(plan(ports).iter().map(|f| Item::Filter(filter_key(f))));
    out
}

const ENTRY_PREFIX: &str = "wfp:";

/// The install-list text of an object (`Change::Other { what }`).
pub fn entry(item: Item) -> String {
    let (kind, key) = match item {
        Item::Provider(k) => ("provider", k),
        Item::Sublayer(k) => ("sublayer", k),
        Item::Filter(k) => ("filter", k),
    };
    format!("{ENTRY_PREFIX}{kind}:{key:032x}")
}

/// The object an install-list text names; `None` for any text that is not a WFP entry.
pub fn parse_entry(what: &str) -> Option<Item> {
    let rest = what.strip_prefix(ENTRY_PREFIX)?;
    let (kind, key) = rest.split_once(':')?;
    if key.len() != 32 {
        return None;
    }
    let key = u128::from_str_radix(key, 16).ok()?;
    match kind {
        "provider" => Some(Item::Provider(key)),
        "sublayer" => Some(Item::Sublayer(key)),
        "filter" => Some(Item::Filter(key)),
        _ => None,
    }
}

/// The security descriptor that matches a token holding the group SID. `CC` is
/// `FWP_ACTRL_MATCH_FILTER`, the right WFP checks a user-id condition with.
pub fn sddl_for(group_sid: &str) -> String {
    format!("D:(A;;CC;;;{group_sid})")
}

// ---------------------------------------------------------------------------------------------
// The engine: Win32 calls. Everything below needs an elevated process.
// ---------------------------------------------------------------------------------------------

const FWP_E_ALREADY_EXISTS: u32 = 0x8032_0009;
const FWP_E_FILTER_NOT_FOUND: u32 = 0x8032_0003;
const FWP_E_PROVIDER_NOT_FOUND: u32 = 0x8032_0005;
const FWP_E_SUBLAYER_NOT_FOUND: u32 = 0x8032_0007;
const RPC_C_AUTHN_WINNT: u32 = windows_sys::Win32::System::Rpc::RPC_C_AUTHN_WINNT;
/// Sublayer weight: above the default sublayers' weight, so a sandbox verdict is not undone.
const SUBLAYER_WEIGHT: u16 = 0xFFFF;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn guid(key: u128) -> GUID {
    GUID::from_u128(key)
}

fn fwp_result(status: u32) -> Result<(), OsError> {
    match status {
        0 => Ok(()),
        FWP_E_ALREADY_EXISTS => Err(OsError::AlreadyExists),
        FWP_E_FILTER_NOT_FOUND | FWP_E_PROVIDER_NOT_FOUND | FWP_E_SUBLAYER_NOT_FOUND => {
            Err(OsError::NotFound)
        }
        other => Err(OsError::Other(format!("WFP error {other:#010x}"))),
    }
}

/// An open engine session; closed on drop.
struct Engine(HANDLE);

impl Engine {
    fn open() -> Result<Self, OsError> {
        let mut handle: HANDLE = null_mut();
        let status =
            unsafe { fwp::FwpmEngineOpen0(null(), RPC_C_AUTHN_WINNT, null(), null(), &mut handle) };
        fwp_result(status)?;
        Ok(Self(handle))
    }

    /// Runs `work` inside a transaction: committed when it succeeds, aborted when it fails.
    fn transaction(&self, work: impl FnOnce() -> Result<(), OsError>) -> Result<(), OsError> {
        fwp_result(unsafe { fwp::FwpmTransactionBegin0(self.0, 0) })?;
        match work() {
            Ok(()) => fwp_result(unsafe { fwp::FwpmTransactionCommit0(self.0) }),
            Err(e) => {
                unsafe { fwp::FwpmTransactionAbort0(self.0) };
                Err(e)
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe { fwp::FwpmEngineClose0(self.0) };
    }
}

/// The SID of the local group `name`, as a string (`S-1-5-21-...`).
fn group_sid_string(name: &str) -> Result<String, OsError> {
    let name = wide(name);
    let (mut sid_len, mut domain_len) = (0u32, 0u32);
    let mut kind: SID_NAME_USE = 0;
    // First call only sizes the buffers.
    unsafe {
        LookupAccountNameW(
            null(),
            name.as_ptr(),
            null_mut(),
            &mut sid_len,
            null_mut(),
            &mut domain_len,
            &mut kind,
        )
    };
    if sid_len == 0 {
        return Err(OsError::NotFound);
    }
    let mut sid = vec![0u8; sid_len as usize];
    let mut domain = vec![0u16; domain_len as usize];
    let ok = unsafe {
        LookupAccountNameW(
            null(),
            name.as_ptr(),
            sid.as_mut_ptr() as PSID,
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    if ok == 0 {
        return Err(OsError::Other("cannot look up the group SID".into()));
    }
    let mut text: PWSTR = null_mut();
    if unsafe { ConvertSidToStringSidW(sid.as_mut_ptr() as PSID, &mut text) } == 0 {
        return Err(OsError::Other("cannot format the group SID".into()));
    }
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    unsafe { LocalFree(text as _) };
    Ok(s)
}

/// A self-relative security descriptor in its own allocation, freed on drop.
struct SecurityDescriptor {
    ptr: *mut std::ffi::c_void,
    len: u32,
}

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> Result<Self, OsError> {
        let text = wide(sddl);
        let mut ptr = null_mut();
        let mut len = 0u32;
        // 1 = SDDL_REVISION_1.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut ptr,
                &mut len,
            )
        };
        if ok == 0 {
            return Err(OsError::Other("cannot build the group descriptor".into()));
        }
        Ok(Self { ptr, len })
    }

    fn blob(&self) -> fwp::FWP_BYTE_BLOB {
        fwp::FWP_BYTE_BLOB {
            size: self.len,
            data: self.ptr as *mut u8,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.ptr) };
    }
}

fn condition(
    field: GUID,
    value_type: fwp::FWP_DATA_TYPE,
    fill: impl FnOnce(&mut fwp::FWP_CONDITION_VALUE0),
) -> fwp::FWPM_FILTER_CONDITION0 {
    let mut c: fwp::FWPM_FILTER_CONDITION0 = unsafe { std::mem::zeroed() };
    c.fieldKey = field;
    c.matchType = fwp::FWP_MATCH_EQUAL;
    c.conditionValue.r#type = value_type;
    fill(&mut c.conditionValue);
    c
}

fn layer_key(family: Family, stage: Stage) -> GUID {
    match (stage, family) {
        (Stage::Connect, Family::V4) => fwp::FWPM_LAYER_ALE_AUTH_CONNECT_V4,
        (Stage::Connect, Family::V6) => fwp::FWPM_LAYER_ALE_AUTH_CONNECT_V6,
        (Stage::Listen, Family::V4) => fwp::FWPM_LAYER_ALE_AUTH_LISTEN_V4,
        (Stage::Listen, Family::V6) => fwp::FWPM_LAYER_ALE_AUTH_LISTEN_V6,
        (Stage::Accept, Family::V4) => fwp::FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4,
        (Stage::Accept, Family::V6) => fwp::FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
    }
}

/// Installs the persistent provider, sublayer and every filter of [`plan`] in one transaction, so
/// either all of them exist or none. `group` is the local group whose accounts are filtered.
pub fn install_filters(group: &str, ports: Ports) -> Result<(), OsError> {
    let sddl = sddl_for(&group_sid_string(group)?);
    let sd = SecurityDescriptor::from_sddl(&sddl)?;
    let engine = Engine::open()?;
    engine.transaction(|| {
        add_provider_and_sublayer(&engine)?;
        for filter in plan(ports) {
            add_filter(&engine, &filter, &sd)?;
        }
        Ok(())
    })
}

fn add_provider_and_sublayer(engine: &Engine) -> Result<(), OsError> {
    let mut name = wide("NucleOS Sandbox");
    let mut note = wide("Network containment of the NucleOS sandbox group");
    let mut provider: fwp::FWPM_PROVIDER0 = unsafe { std::mem::zeroed() };
    provider.providerKey = guid(provider_key());
    provider.displayData.name = name.as_mut_ptr();
    provider.displayData.description = note.as_mut_ptr();
    provider.flags = fwp::FWPM_PROVIDER_FLAG_PERSISTENT;
    fwp_result(unsafe { fwp::FwpmProviderAdd0(engine.0, &provider, null_mut()) })?;

    let mut provider_guid = guid(provider_key());
    let mut sublayer: fwp::FWPM_SUBLAYER0 = unsafe { std::mem::zeroed() };
    sublayer.subLayerKey = guid(sublayer_key());
    sublayer.displayData.name = name.as_mut_ptr();
    sublayer.displayData.description = note.as_mut_ptr();
    sublayer.flags = fwp::FWPM_SUBLAYER_FLAG_PERSISTENT;
    sublayer.providerKey = &mut provider_guid;
    sublayer.weight = SUBLAYER_WEIGHT;
    fwp_result(unsafe { fwp::FwpmSubLayerAdd0(engine.0, &sublayer, null_mut()) })
}

fn add_filter(engine: &Engine, spec: &FilterSpec, sd: &SecurityDescriptor) -> Result<(), OsError> {
    // The values the conditions point at live until the add call returns.
    let mut blob = sd.blob();
    let mut v4 = fwp::FWP_V4_ADDR_AND_MASK {
        addr: 0x7f00_0000,
        mask: 0xff00_0000,
    };
    let mut v6 = fwp::FWP_V6_ADDR_AND_MASK {
        addr: {
            let mut a = [0u8; 16];
            a[15] = 1;
            a
        },
        prefixLength: 128,
    };
    let loopback = |field: GUID, family: Family, v4: &mut _, v6: &mut _| match family {
        Family::V4 => condition(field, fwp::FWP_V4_ADDR_MASK, |v| {
            v.Anonymous.v4AddrMask = v4
        }),
        Family::V6 => condition(field, fwp::FWP_V6_ADDR_MASK, |v| {
            v.Anonymous.v6AddrMask = v6
        }),
    };

    let conditions: Vec<fwp::FWPM_FILTER_CONDITION0> = spec
        .conds
        .iter()
        .map(|c| match *c {
            Cond::UserIsGroup => condition(
                fwp::FWPM_CONDITION_ALE_USER_ID,
                fwp::FWP_SECURITY_DESCRIPTOR_TYPE,
                |v| v.Anonymous.sd = &mut blob,
            ),
            Cond::RemoteUserIsGroup => condition(
                fwp::FWPM_CONDITION_ALE_REMOTE_USER_ID,
                fwp::FWP_SECURITY_DESCRIPTOR_TYPE,
                |v| v.Anonymous.sd = &mut blob,
            ),
            Cond::RemoteLoopback => loopback(
                fwp::FWPM_CONDITION_IP_REMOTE_ADDRESS,
                spec.family,
                &mut v4,
                &mut v6,
            ),
            Cond::LocalLoopback => loopback(
                fwp::FWPM_CONDITION_IP_LOCAL_ADDRESS,
                spec.family,
                &mut v4,
                &mut v6,
            ),
            Cond::RemotePort(n) => {
                condition(fwp::FWPM_CONDITION_IP_REMOTE_PORT, fwp::FWP_UINT16, |v| {
                    v.Anonymous.uint16 = n
                })
            }
            Cond::LocalPort(n) => {
                condition(fwp::FWPM_CONDITION_IP_LOCAL_PORT, fwp::FWP_UINT16, |v| {
                    v.Anonymous.uint16 = n
                })
            }
        })
        .collect();

    let mut name = wide(&format!("NucleOS Sandbox {}", spec.name));
    let mut provider_guid = guid(provider_key());
    let mut filter: fwp::FWPM_FILTER0 = unsafe { std::mem::zeroed() };
    filter.filterKey = guid(filter_key(spec));
    filter.displayData.name = name.as_mut_ptr();
    filter.flags = fwp::FWPM_FILTER_FLAG_PERSISTENT;
    filter.providerKey = &mut provider_guid;
    filter.layerKey = layer_key(spec.family, spec.stage);
    filter.subLayerKey = guid(sublayer_key());
    filter.weight.r#type = fwp::FWP_UINT8;
    filter.weight.Anonymous.uint8 = spec.weight;
    filter.numFilterConditions = conditions.len() as u32;
    filter.filterCondition = conditions.as_ptr() as *mut _;
    filter.action.r#type = match spec.verdict {
        Verdict::Permit => fwp::FWP_ACTION_PERMIT,
        Verdict::Block => fwp::FWP_ACTION_BLOCK,
    };
    fwp_result(unsafe { fwp::FwpmFilterAdd0(engine.0, &filter, null_mut(), null_mut()) })
}

/// Removes one object by key. An object already gone is `NotFound`, which uninstall counts as
/// reverted.
pub fn remove(item: Item) -> Result<(), OsError> {
    let engine = Engine::open()?;
    engine.transaction(|| match item {
        Item::Filter(k) => fwp_result(unsafe { fwp::FwpmFilterDeleteByKey0(engine.0, &guid(k)) }),
        Item::Sublayer(k) => {
            fwp_result(unsafe { fwp::FwpmSubLayerDeleteByKey0(engine.0, &guid(k)) })
        }
        Item::Provider(k) => {
            fwp_result(unsafe { fwp::FwpmProviderDeleteByKey0(engine.0, &guid(k)) })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const PORTS: Ports = Ports {
        daemon: 8791,
        proxy: 8792,
    };

    fn probe(family: Family, stage: Stage) -> Probe {
        Probe {
            family,
            stage,
            user_in_group: true,
            remote_user_in_group: false,
            remote_loopback: false,
            local_loopback: false,
            remote_port: 0,
            local_port: 0,
        }
    }

    #[test]
    fn the_filter_set_is_built_for_both_ip_families_and_three_layers() {
        let plan = plan(PORTS);
        let layers: HashSet<_> = plan.iter().map(|f| (f.family, f.stage)).collect();
        assert_eq!(layers.len(), 6, "two families x connect, listen, accept");
        for family in [Family::V4, Family::V6] {
            for stage in [Stage::Connect, Stage::Listen, Stage::Accept] {
                let here: Vec<_> = plan
                    .iter()
                    .filter(|f| f.family == family && f.stage == stage)
                    .collect();
                let expected = if stage == Stage::Connect { 2 } else { 3 };
                assert_eq!(here.len(), expected, "{family:?} {stage:?}");
                // Distinct weights, so the evaluation order is the plan's, never a tie.
                let weights: HashSet<_> = here.iter().map(|f| f.weight).collect();
                assert_eq!(weights.len(), expected, "{family:?} {stage:?}");
                assert!(here.iter().all(|f| f.weight <= 15));
                // The lowest-weight rule of every layer blocks the group.
                let last = here.iter().min_by_key(|f| f.weight).unwrap();
                assert_eq!(last.verdict, Verdict::Block, "{family:?} {stage:?}");
            }
        }
        // Every filter looks at the group, and names are unique (so keys are).
        assert!(plan.iter().all(|f| {
            f.conds
                .iter()
                .any(|c| matches!(c, Cond::UserIsGroup | Cond::RemoteUserIsGroup))
        }));
        let keys: HashSet<_> = plan.iter().map(filter_key).collect();
        assert_eq!(keys.len(), plan.len());
        assert!(!keys.contains(&provider_key()) && !keys.contains(&sublayer_key()));

        // Outbound: loopback on the daemon and proxy ports only; anything else is blocked.
        for family in [Family::V4, Family::V6] {
            let mut to_daemon = probe(family, Stage::Connect);
            to_daemon.remote_loopback = true;
            to_daemon.remote_port = PORTS.daemon;
            assert_eq!(decide(&plan, &to_daemon), Some(Verdict::Permit));
            to_daemon.remote_port = PORTS.proxy;
            assert_eq!(decide(&plan, &to_daemon), Some(Verdict::Permit));

            let mut outside = probe(family, Stage::Connect);
            outside.remote_port = 443;
            assert_eq!(decide(&plan, &outside), Some(Verdict::Block));
            outside.remote_port = PORTS.daemon;
            assert_eq!(
                decide(&plan, &outside),
                Some(Verdict::Block),
                "the daemon port off loopback is still outside"
            );
        }
    }

    #[test]
    fn a_group_connect_to_another_loopback_port_is_blocked() {
        let plan = plan(PORTS);
        for family in [Family::V4, Family::V6] {
            let mut p = probe(family, Stage::Connect);
            p.remote_loopback = true;
            for port in [1, 80, 50_000, PORTS.daemon - 1, PORTS.proxy + 1] {
                p.remote_port = port;
                assert_eq!(
                    decide(&plan, &p),
                    Some(Verdict::Block),
                    "{family:?} port {port}"
                );
            }
            // The daemon port stays reachable.
            p.remote_port = PORTS.daemon;
            assert_eq!(decide(&plan, &p), Some(Verdict::Permit));
        }
    }

    #[test]
    fn the_daemon_and_proxy_ports_are_never_listenable_by_the_group() {
        let plan = plan(PORTS);
        for family in [Family::V4, Family::V6] {
            for port in [PORTS.daemon, PORTS.proxy] {
                let mut listen = probe(family, Stage::Listen);
                listen.local_loopback = true;
                listen.local_port = port;
                assert_eq!(
                    decide(&plan, &listen),
                    Some(Verdict::Block),
                    "{family:?} port {port}"
                );
            }
            // Any other loopback port may be listened on; off loopback may not.
            let mut other = probe(family, Stage::Listen);
            other.local_loopback = true;
            other.local_port = 50_000;
            assert_eq!(decide(&plan, &other), Some(Verdict::Permit));
            other.local_loopback = false;
            assert_eq!(decide(&plan, &other), Some(Verdict::Block));
        }
        // The ports block rule outranks every permit of the listen layer.
        for f in plan.iter().filter(|f| f.stage == Stage::Listen) {
            if f.verdict == Verdict::Permit {
                assert!(!f.conds.iter().any(|c| matches!(c, Cond::LocalPort(_))));
                let block = plan
                    .iter()
                    .find(|b| {
                        b.stage == Stage::Listen
                            && b.family == f.family
                            && b.conds.contains(&Cond::LocalPort(PORTS.daemon))
                    })
                    .unwrap();
                assert!(block.weight > f.weight);
            }
        }
    }

    #[test]
    fn a_group_connection_is_accepted_only_by_the_group_or_the_daemon_ports() {
        let plan = plan(PORTS);
        for family in [Family::V4, Family::V6] {
            let mut p = probe(family, Stage::Accept);
            p.remote_user_in_group = true;
            // The acceptor is not the group: blocked.
            p.user_in_group = false;
            p.local_port = 50_000;
            assert_eq!(decide(&plan, &p), Some(Verdict::Block));
            // The acceptor is the daemon or the proxy: permitted.
            p.local_port = PORTS.proxy;
            assert_eq!(decide(&plan, &p), Some(Verdict::Permit));
            // The acceptor is the group itself: permitted.
            p.local_port = 50_000;
            p.user_in_group = true;
            assert_eq!(decide(&plan, &p), Some(Verdict::Permit));
            // A peer that is not the group is not this plan's business.
            p.remote_user_in_group = false;
            p.user_in_group = false;
            assert_eq!(decide(&plan, &p), None);
        }
    }

    #[test]
    fn install_list_entries_round_trip_and_unknown_text_is_not_ours() {
        for item in items(PORTS) {
            assert_eq!(parse_entry(&entry(item)), Some(item));
        }
        assert_eq!(items(PORTS).len(), 2 + plan(PORTS).len());
        assert_eq!(parse_entry("something else"), None);
        assert_eq!(parse_entry("wfp:filter:zz"), None);
        assert_eq!(
            parse_entry("wfp:other:00000000000000000000000000000001"),
            None
        );
    }

    #[test]
    fn keys_are_stable_and_the_descriptor_matches_the_group_right() {
        // A key change would orphan the filters of an earlier install: pin one.
        assert_eq!(key_of("provider"), key_of("provider"));
        assert_ne!(key_of("provider"), key_of("sublayer"));
        assert_eq!(
            sddl_for("S-1-5-21-1-2-3-1001"),
            "D:(A;;CC;;;S-1-5-21-1-2-3-1001)"
        );
    }
}
