//! The states each diagram skeleton knows (spec 2026-12-13-diagramas-vivos §0.2).
//!
//! The extractor (`map/states.rs`) reads the states the code writes; a table holding one that is not
//! listed here is reported in `States::outdated`, so its diagram is shown as outdated.

/// Per table, the `status` values its diagram draws.
pub const KNOWN_STATES: &[(&str, &[&str])] = &[
    (
        "runs",
        &[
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
