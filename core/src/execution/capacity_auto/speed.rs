//! §spec 2026-11-28-limites-auto-capacidade-design (history-ok: the spec's name)
//!
//! The `speed.yaml` numbers of a project in mode `auto`: `tree.max_live_branches` (mode
//! `tree.max_live_branches_mode`) and `max_live` (mode `max_live_mode`, under `nodes:` or at the top
//! level, as `max_live` itself is read). A mode is `fixed` unless it reads `auto`. In `auto` the
//! configured number is the floor and the value floats on the shared controller (`super::step`),
//! advanced by the same scheduler tick as the settings numbers; every fallback answers the
//! configured number. `tree.floor_gb` has no mode: it is a safety threshold and keeps refusing
//! admission in either mode. `max_nodes` has none either: it guards the blast radius, not capacity.

use super::Number;
use sqlx::SqlitePool;
use std::collections::BTreeMap;

/// `tree.max_live_branches`, per project.
pub const LIVE_BRANCHES: &str = "live_branches";
/// `nodes.max_live`, per project.
pub const MAX_LIVE: &str = "max_live";
const AUTO: &str = "auto";

/// The live-state key of `number` for the project at `root`. Separators, a trailing separator and,
/// on Windows, case do not make two keys of one root (a manifest writes forward slashes, the
/// project settings may not).
pub fn key(number: &str, root: &str) -> String {
    let mut root = root.trim().replace('\\', "/");
    while root.len() > 1 && root.ends_with('/') {
        root.pop();
    }
    if cfg!(windows) {
        root = root.to_lowercase();
    }
    format!("{number}:{root}")
}

fn parse(text: &str) -> Option<serde_yaml::Value> {
    serde_yaml::from_str(text).ok()
}

fn reads_auto(value: Option<&serde_yaml::Value>) -> bool {
    value.and_then(serde_yaml::Value::as_str).map(str::trim) == Some(AUTO)
}

/// Whether `tree.max_live_branches_mode` of a `speed.yaml` text is `auto`.
pub fn live_branches_auto(text: &str) -> bool {
    parse(text).is_some_and(|doc| {
        reads_auto(
            doc.get("tree")
                .and_then(|tree| tree.get("max_live_branches_mode")),
        )
    })
}

/// Whether `max_live_mode` of a `speed.yaml` text is `auto`: under `nodes:`, else at the top level.
pub fn max_live_auto(text: &str) -> bool {
    parse(text).is_some_and(|doc| {
        reads_auto(
            doc.get("nodes")
                .and_then(|nodes| nodes.get("max_live_mode"))
                .or_else(|| doc.get("max_live_mode")),
        )
    })
}

/// The per-tree branch cap of the project at `root` in its mode: `fixed` (the configured cap) or
/// the daemon's auto value, never below it.
pub fn live_branches_in_mode(text: &str, root: &str, fixed: usize) -> usize {
    live_branches_with(text, root, fixed, super::effective)
}

/// [`live_branches_in_mode`] on the auto values `effective` answers.
pub fn live_branches_with(
    text: &str,
    root: &str,
    fixed: usize,
    effective: impl Fn(&str, i64) -> i64,
) -> usize {
    if !live_branches_auto(text) {
        return fixed;
    }
    let Ok(floor) = i64::try_from(fixed) else {
        return fixed;
    };
    usize::try_from(effective(&key(LIVE_BRANCHES, root), floor))
        .unwrap_or(fixed)
        .max(fixed)
}

/// The live-node cap of the project at `root` in its mode: `fixed` (the configured `max_live`) or
/// the daemon's auto value, never below it.
pub fn max_live_in_mode(text: &str, root: &str, fixed: i64) -> i64 {
    max_live_with(text, root, fixed, super::effective)
}

/// [`max_live_in_mode`] on the auto values `effective` answers.
pub fn max_live_with(
    text: &str,
    root: &str,
    fixed: i64,
    effective: impl Fn(&str, i64) -> i64,
) -> i64 {
    if !max_live_auto(text) {
        return fixed;
    }
    effective(&key(MAX_LIVE, root), fixed).max(fixed)
}

/// The auto numbers of one project's `speed.yaml` text, each with its configured value as the
/// floor, read by the same parsers the admission paths use so the floors match. `h_branches` is the
/// branch cap's hardware ceiling, `h_live` the live-node cap's. Numbers in mode `fixed` are left
/// out: their readers never ask the live state.
pub fn numbers_of(root: &str, text: &str, h_branches: i64, h_live: i64) -> Vec<Number> {
    let mut out = Vec::new();
    if live_branches_auto(text) {
        let (_, cap) = crate::tree_job::slots::limits_from_yaml(text);
        if let Ok(cap) = i64::try_from(cap) {
            out.push((key(LIVE_BRANCHES, root), AUTO.to_owned(), cap, h_branches));
        }
    }
    if max_live_auto(text) {
        let fixed = crate::conductor::depth::TreeLimits::from_yaml(text).max_live;
        out.push((key(MAX_LIVE, root), AUTO.to_owned(), fixed, h_live));
    }
    out
}

/// The auto numbers of every project at `roots`. The branch cap's ceiling is `h` (the cores the
/// settings numbers use, `capacity_for_cores`); disk stays the business of `floor_gb`, which keeps
/// refusing on its own. The live-node cap's ceiling is the logical cores: a live node mostly waits
/// on its model. A root whose `speed.yaml` cannot be read gives no numbers.
pub fn configured(roots: &[String], h: i64) -> Vec<Number> {
    let h_live = i64::try_from(num_cpus::get()).unwrap_or(1).max(1);
    let mut by_key = BTreeMap::new();
    for root in roots {
        let path = std::path::Path::new(root).join(".nucleos/workflow/speed.yaml");
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for number in numbers_of(root, &text, h, h_live) {
            by_key.entry(number.0.clone()).or_insert(number);
        }
    }
    by_key.into_values().collect()
}

/// The project roots the settings know. Unreadable settings give none.
pub async fn project_roots(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT project_root FROM autopilot_state
         WHERE project_root IS NOT NULL AND project_root != ''",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests;
