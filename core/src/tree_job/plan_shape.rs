//! The shape of a tree's plan: what its `base` links cost in parallelism. Warnings only, nothing
//! here refuses a start. The graph is the manifest's branches plus the starts still pending (a base
//! may not have started yet); a merged or dropped part cuts the chain that ran through it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use super::http::job_lock;
use super::model::Manifest;
use super::slots::tree_limits;
use super::store;
use crate::state::AppState;
use crate::work_nodes::sets_overlap;

/// The length from which a pure chain is worth a warning, unless speed.yaml says otherwise.
const DEFAULT_CHAIN_ADVICE_MIN_BRANCHES: usize = 4;
/// The last chain length warned about, per parent (`""` for the root's parts).
const WARNED_KEY: &str = "chain_advice_len";
/// The most parts the plan ever allowed to run at once.
const PARALLELISM_KEY: &str = "parallelism_possible";
/// The most branches of this tree that were ever live at once.
const OBSERVED_KEY: &str = "parallelism_observed";

struct Part {
    paths: Vec<String>,
    base: Option<String>,
    base_reason: Option<String>,
    parent: Option<String>,
    /// Still to be merged.
    open: bool,
}

type Parts = BTreeMap<String, Part>;

fn parts(manifest: &Manifest) -> Parts {
    let mut parts: Parts = manifest
        .branches
        .iter()
        // The root's own branch coordinates the plan; it is not one of its parts.
        .filter(|(name, _)| name.as_str() != super::root::ROOT_BRANCH)
        .map(|(name, branch)| {
            let part = Part {
                paths: branch.paths.clone(),
                base: branch.base.clone(),
                base_reason: branch.base_reason.clone(),
                parent: branch.parent.clone(),
                open: !matches!(branch.state.as_str(), "merged" | "dropped"),
            };
            (name.clone(), part)
        })
        .collect();
    let pending = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object);
    for (name, record) in pending.into_iter().flatten() {
        let text = |key: &str| record[key].as_str().map(str::to_owned);
        parts.entry(name.clone()).or_insert_with(|| Part {
            paths: record["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|path| path.as_str().map(str::to_owned))
                .collect(),
            base: text("base"),
            base_reason: text("base_reason"),
            parent: text("parent"),
            open: true,
        });
    }
    parts
}

/// A `base` that shares no path with the part and comes with no reason.
fn base_advice(parts: &Parts, name: &str) -> Option<String> {
    let part = parts.get(name)?;
    let base_name = part.base.as_deref()?;
    let base = parts.get(base_name)?;
    let explained = part
        .base_reason
        .as_deref()
        .is_some_and(|reason| !reason.trim().is_empty());
    (!explained && sets_overlap(&part.paths, &base.paths).is_none()).then(|| {
        format!(
            "base {base_name} owns no path of this part; confirm a real dependency or drop base"
        )
    })
}

/// How many open parts `parent` has, when each one waits for the one before it.
fn pure_chain_len(parts: &Parts, parent: Option<&str>) -> Option<usize> {
    let siblings: BTreeMap<&str, &Part> = parts
        .iter()
        .filter(|(_, part)| part.open && part.parent.as_deref() == parent)
        .map(|(name, part)| (name.as_str(), part))
        .collect();
    let mut root = None;
    let mut next: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, part) in &siblings {
        match part
            .base
            .as_deref()
            .filter(|base| siblings.contains_key(base))
        {
            Some(base) => {
                if next.insert(base, name).is_some() {
                    return None;
                }
            }
            None => {
                if root.replace(*name).is_some() {
                    return None;
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut at = root;
    while let Some(name) = at {
        if !seen.insert(name) {
            return None;
        }
        at = next.get(name).copied();
    }
    (seen.len() == siblings.len()).then_some(siblings.len())
}

fn chain_message(len: usize, max_live: usize) -> String {
    format!(
        "plan is a pure chain of {len} parts, parallelism will be 1 with max_live_branches {max_live}"
    )
}

fn warned_chain(parts: &Parts, parent: Option<&str>, min: usize, max_live: usize) -> Option<usize> {
    pure_chain_len(parts, parent).filter(|len| *len >= min.max(2) && max_live >= 2)
}

/// Open parts no other open part is based on: the leaves of the base forest.
fn leaf_count(parts: &Parts) -> usize {
    let based_on: BTreeSet<&str> = parts
        .values()
        .filter(|part| part.open)
        .filter_map(|part| part.base.as_deref())
        .collect();
    parts
        .iter()
        .filter(|(name, part)| part.open && !based_on.contains(name.as_str()))
        .count()
}

fn chain_min_from_yaml(text: &str) -> Option<usize> {
    let doc: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    doc.get("tree")?
        .get("chain_advice_min_branches")?
        .as_u64()
        .and_then(|min| usize::try_from(min).ok())
}

fn chain_min(project_root: &str) -> usize {
    std::fs::read_to_string(Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .ok()
        .and_then(|text| chain_min_from_yaml(&text))
        .unwrap_or(DEFAULT_CHAIN_ADVICE_MIN_BRANCHES)
}

/// Take note of a start of `name`: the advice it is answered with, and whether the manifest changed.
/// `speak` is false for an answer nobody reads, which must not use up the chain warning.
fn note_start(
    manifest: &mut Manifest,
    name: &str,
    min: usize,
    max_live: usize,
    speak: bool,
) -> (Vec<String>, bool) {
    let parts = parts(manifest);
    let mut changed = false;
    let leaves = leaf_count(&parts) as u64;
    let stored = manifest.extra.get(PARALLELISM_KEY).and_then(Value::as_u64);
    if stored.is_none_or(|stored| leaves > stored) {
        manifest
            .extra
            .insert(PARALLELISM_KEY.to_owned(), json!(leaves));
        changed = true;
    }
    if !speak {
        return (Vec::new(), changed);
    }
    let mut advice: Vec<String> = base_advice(&parts, name).into_iter().collect();
    let parent = parts.get(name).and_then(|part| part.parent.as_deref());
    if let Some(len) = warned_chain(&parts, parent, min, max_live) {
        let key = parent.unwrap_or_default();
        let mut warned: Map<String, Value> = manifest
            .extra
            .get(WARNED_KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if warned.get(key).and_then(Value::as_u64) != Some(len as u64) {
            advice.push(chain_message(len, max_live));
            warned.insert(key.to_owned(), json!(len));
            manifest
                .extra
                .insert(WARNED_KEY.to_owned(), Value::Object(warned));
            changed = true;
        }
    }
    (advice, changed)
}

/// Keep `live` if it is the most seen; whether the manifest changed.
fn note_observed(manifest: &mut Manifest, live: usize) -> bool {
    let live = live as u64;
    let stored = manifest.extra.get(OBSERVED_KEY).and_then(Value::as_u64);
    if live <= stored.unwrap_or(0) {
        return false;
    }
    manifest.extra.insert(OBSERVED_KEY.to_owned(), json!(live));
    true
}

/// Every warning that holds for the plan as it stands, for the tree status.
fn current_advice(manifest: &Manifest, min: usize, max_live: usize) -> Vec<String> {
    let parts = parts(manifest);
    let mut advice: Vec<String> = parts
        .iter()
        .filter(|(_, part)| part.open)
        .filter_map(|(name, _)| base_advice(&parts, name).map(|text| format!("{name}: {text}")))
        .collect();
    let parents: BTreeSet<Option<&str>> = parts.values().map(|p| p.parent.as_deref()).collect();
    advice.extend(parents.into_iter().filter_map(|parent| {
        let text = chain_message(warned_chain(&parts, parent, min, max_live)?, max_live);
        Some(match parent {
            Some(parent) => format!("{parent}: {text}"),
            None => text,
        })
    }));
    advice
}

/// The `advice` of the tree status, under the project's own limits.
pub(super) fn status_advice(manifest: &Manifest) -> Vec<String> {
    let (_, max_live) = tree_limits(&manifest.project_root);
    current_advice(manifest, chain_min(&manifest.project_root), max_live)
}

/// After an accepted start: store what it did to the plan's shape and to the observed live maximum,
/// and put `advice`, if any, in its answer. A failure here is logged and never fails the start.
pub(super) async fn advise_start(
    state: &AppState,
    job_id: &str,
    name: &str,
    speak: bool,
    answer: &mut Value,
) {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let mut job = match store::load(&state.pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(job = job_id, %error, "could not read the job to check its plan");
            return;
        }
    };
    let (_, max_live) = tree_limits(&job.manifest.project_root);
    let min = chain_min(&job.manifest.project_root);
    let (advice, shaped) = note_start(&mut job.manifest, name, min, max_live, speak);
    // The direct start and the driver's replay of a pending one both end up here, with the run of
    // the new branch already bound to its node.
    let live = super::slots::consuming_leaves(&state.pool, &job.manifest).await;
    let peaked = note_observed(&mut job.manifest, live);
    if (shaped || peaked)
        && let Err(error) = store::update(&state.pool, &job).await
    {
        tracing::warn!(job = job_id, %error, "could not store the shape of the plan");
    }
    if !advice.is_empty()
        && let Some(answer) = answer.as_object_mut()
    {
        answer.insert("advice".to_owned(), json!(advice));
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::Branch;
    use super::*;

    fn manifest() -> Manifest {
        Manifest::new("tree", "feat/x", "goal", "/nowhere", &[])
    }

    fn add(manifest: &mut Manifest, name: &str, path: &str, base: Option<&str>) {
        let branch = Branch::new(name, &[path.to_owned()], "core", base);
        manifest.branches.insert(name.to_owned(), branch);
    }

    /// `p1 <- p2 <- ... <- p<len>`, all over the same directory.
    fn chain(manifest: &mut Manifest, len: usize) {
        for n in 1..=len {
            let base = (n > 1).then(|| format!("p{}", n - 1));
            add(manifest, &format!("p{n}"), "src/**", base.as_deref());
        }
    }

    fn set_pending(manifest: &mut Manifest, name: &str, base: &str) {
        manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ name: { "paths": ["src/**"], "base": base } }),
        );
    }

    #[test]
    fn base_without_reason_and_disjoint_paths_advises() {
        let mut plan = manifest();
        add(&mut plan, "a", "a/**", None);
        add(&mut plan, "b", "b/**", Some("a"));
        let (advice, _) = note_start(&mut plan, "b", 4, 4, true);
        assert_eq!(
            advice,
            ["base a owns no path of this part; confirm a real dependency or drop base"]
        );
        plan.branches.get_mut("b").unwrap().base_reason = Some("needs its types".to_owned());
        assert!(note_start(&mut plan, "b", 4, 4, true).0.is_empty());
    }

    #[test]
    fn base_with_overlapping_paths_does_not_advise() {
        let mut plan = manifest();
        add(&mut plan, "a", "src/**", None);
        add(&mut plan, "b", "src/b.rs", Some("a"));
        assert!(note_start(&mut plan, "b", 4, 4, true).0.is_empty());
    }

    #[test]
    fn pure_chain_advises_on_every_start_once_the_threshold_is_met() {
        let mut plan = manifest();
        chain(&mut plan, 3);
        assert!(note_start(&mut plan, "p3", 4, 4, true).0.is_empty());
        chain(&mut plan, 4);
        assert_eq!(
            note_start(&mut plan, "p4", 4, 4, true).0,
            ["plan is a pure chain of 4 parts, parallelism will be 1 with max_live_branches 4"]
        );
        chain(&mut plan, 5);
        assert_eq!(note_start(&mut plan, "p5", 4, 4, true).0.len(), 1);
    }

    #[test]
    fn chain_advice_counts_pending_bases() {
        let mut plan = manifest();
        chain(&mut plan, 3);
        set_pending(&mut plan, "p4", "p3");
        assert_eq!(note_start(&mut plan, "p4", 4, 2, true).0.len(), 1);
        plan.branches.get_mut("p1").unwrap().state = "merged".to_owned();
        assert_eq!(pure_chain_len(&parts(&plan), None), Some(3));
    }

    #[test]
    fn chain_advice_repeats_only_when_the_length_changes() {
        let mut plan = manifest();
        chain(&mut plan, 4);
        assert!(note_start(&mut plan, "p4", 4, 4, false).0.is_empty());
        assert_eq!(note_start(&mut plan, "p4", 4, 4, true).0.len(), 1);
        assert!(note_start(&mut plan, "p4", 4, 4, true).0.is_empty());
        assert_eq!(current_advice(&plan, 4, 4).len(), 1);
        chain(&mut plan, 5);
        assert_eq!(note_start(&mut plan, "p5", 4, 4, true).0.len(), 1);
        assert!(current_advice(&plan, 4, 1).is_empty());
    }

    #[test]
    fn diamond_plan_gives_no_chain_advice() {
        let mut plan = manifest();
        add(&mut plan, "a", "src/**", None);
        add(&mut plan, "b", "src/**", Some("a"));
        add(&mut plan, "c", "src/**", Some("a"));
        add(&mut plan, "d", "src/**", Some("b"));
        assert!(note_start(&mut plan, "d", 4, 4, true).0.is_empty());
    }

    #[test]
    fn chain_advice_threshold_reads_speed_yaml() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_string_lossy().into_owned();
        assert_eq!(chain_min(&path), DEFAULT_CHAIN_ADVICE_MIN_BRANCHES);
        let dir = root.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("speed.yaml"),
            "tree:\n  chain_advice_min_branches: 2\n",
        )
        .unwrap();
        assert_eq!(chain_min(&path), 2);
    }

    #[test]
    fn parallelism_possible_is_the_leaf_count_of_the_base_forest() {
        let mut plan = manifest();
        add(&mut plan, "a", "a/**", None);
        add(&mut plan, "b", "b/**", Some("a"));
        add(&mut plan, "c", "c/**", Some("a"));
        add(&mut plan, "d", "d/**", None);
        set_pending(&mut plan, "e", "d");
        assert_eq!(leaf_count(&parts(&plan)), 3);
        note_start(&mut plan, "d", 4, 4, true);
        for name in ["b", "c"] {
            plan.branches.get_mut(name).unwrap().state = "merged".to_owned();
        }
        assert_eq!(leaf_count(&parts(&plan)), 2);
        note_start(&mut plan, "d", 4, 4, true);
        // The stored figure is the maximum seen.
        assert_eq!(plan.extra[PARALLELISM_KEY], 3);
    }
}
