//! The states each diagram skeleton knows (diagramas vivos spec §0.2).
//!
//! The extractor (`map/states.rs`) reads the states the code writes; a table holding one that is not
//! listed here is reported in `States::outdated`, so its diagram is shown as outdated.

/// Per table, the `status` values its diagram draws.
pub const KNOWN_STATES: &[(&str, &[&str])] = &[
    (
        "runs",
        &[
            "queued",
            "running",
            "awaiting_approval",
            "completed",
            "failed",
            "timed_out",
            "cancelled",
            "interrupted",
            "superseded",
        ],
    ),
    // The CHECK of migration 0218.
    (
        "vcs_requests",
        &[
            "awaiting_approval",
            "awaiting_owner",
            "queued",
            "awaiting_gate",
            "running",
            "succeeded",
            "failed",
            "blocked",
            "rejected",
            "cancelled",
            "interrupted",
            "escalated",
        ],
    ),
];

/// A lifecycle that is not a `status` column, or whose moves are drawn too. Its words are the ones
/// the transition log records.
#[derive(Debug)]
pub struct Skeleton {
    /// The `entity_kind` of the log.
    pub entity: &'static str,
    /// The extractor's machines, (table, column), that draw this lifecycle from the code.
    pub machines: &'static [(&'static str, &'static str)],
    pub states: &'static [&'static str],
    pub transitions: &'static [(&'static str, &'static str)],
}

pub const SKELETONS: &[Skeleton] = &[
    Skeleton {
        entity: "tree_branch",
        machines: &[("BRANCH_STATES", "const"), ("tree_branches", "state")],
        states: &[
            "queued",
            "open",
            "building",
            "gating",
            "green",
            "red",
            "reviewing",
            "fixing",
            "merged",
            "parked",
            "dropped",
            // A docs-layer branch ends here instead of `merged`.
            "done",
            // Logged when a branch leaves the manifest.
            "removed",
        ],
        transitions: &[
            ("queued", "open"),
            ("queued", "building"),
            ("queued", "parked"),
            ("queued", "dropped"),
            ("open", "building"),
            ("open", "parked"),
            ("open", "dropped"),
            ("building", "gating"),
            ("building", "green"),
            ("building", "red"),
            ("building", "done"),
            ("building", "parked"),
            ("building", "dropped"),
            ("gating", "green"),
            ("gating", "red"),
            ("gating", "parked"),
            ("green", "gating"),
            ("green", "red"),
            ("green", "reviewing"),
            ("green", "fixing"),
            ("green", "merged"),
            ("green", "parked"),
            ("red", "gating"),
            ("red", "green"),
            ("red", "fixing"),
            ("red", "parked"),
            ("red", "dropped"),
            ("reviewing", "gating"),
            ("reviewing", "green"),
            ("reviewing", "red"),
            ("reviewing", "fixing"),
            ("reviewing", "parked"),
            ("fixing", "gating"),
            ("fixing", "green"),
            ("fixing", "red"),
            ("fixing", "reviewing"),
            ("fixing", "parked"),
            ("fixing", "dropped"),
            ("parked", "queued"),
            ("parked", "open"),
            ("parked", "building"),
            ("parked", "gating"),
            ("parked", "green"),
            ("parked", "red"),
            ("parked", "reviewing"),
            ("parked", "fixing"),
            ("parked", "dropped"),
        ],
    },
    Skeleton {
        entity: "postgate",
        machines: &[("PostgateState", "enum")],
        states: &[
            "idle",
            "held",
            "covered",
            "running",
            "green",
            "flake_check",
            "bisect",
            "probe",
            "reported",
            "reverting",
            "reverted",
            "fix_branch",
            // Logged when a report names the culprit already reported.
            "red",
        ],
        transitions: &[
            ("idle", "held"),
            ("idle", "covered"),
            ("idle", "running"),
            ("held", "running"),
            ("running", "green"),
            ("running", "flake_check"),
            ("running", "bisect"),
            ("flake_check", "green"),
            ("flake_check", "bisect"),
            ("flake_check", "reported"),
            ("flake_check", "red"),
            ("bisect", "probe"),
            ("bisect", "reported"),
            ("bisect", "flake_check"),
            ("bisect", "green"),
            ("bisect", "red"),
            ("probe", "bisect"),
            ("reported", "reverting"),
            ("reported", "green"),
            ("reported", "flake_check"),
            ("reported", "bisect"),
            ("reverting", "reverted"),
            ("reverting", "reported"),
            ("reverted", "fix_branch"),
        ],
    },
    Skeleton {
        entity: "chat_ask",
        machines: &[("chat_asks", "status")],
        states: &["pending", "answered", "expired"],
        transitions: &[("pending", "answered"), ("pending", "expired")],
    },
];

/// The skeleton that draws the extractor's machine `(table, column)`.
pub fn of_machine(table: &str, column: &str) -> Option<&'static Skeleton> {
    SKELETONS
        .iter()
        .find(|s| s.machines.contains(&(table, column)))
}

/// A code name as the log spells it: an enum variant `FlakeCheck` is `flake_check`.
fn word(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    for (at, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && at > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

impl Skeleton {
    pub fn draws_state(&self, state: &str) -> bool {
        self.states.contains(&word(state).as_str())
    }

    pub fn draws_transition(&self, from: &str, to: &str) -> bool {
        let (from, to) = (word(from), word(to));
        self.transitions.contains(&(from.as_str(), to.as_str()))
    }
}

/// The states of `states` that the skeleton of `table` does not draw. A table with no skeleton
/// draws whatever the code has, so it has none.
pub fn unknown<'a>(table: &str, states: &'a [String]) -> Vec<&'a str> {
    let Some((_, known)) = KNOWN_STATES.iter().find(|(name, _)| *name == table) else {
        return Vec::new();
    };
    states
        .iter()
        .map(String::as_str)
        .filter(|state| !known.contains(state))
        .collect()
}
