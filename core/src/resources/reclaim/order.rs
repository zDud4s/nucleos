//! The order in which due sites are reclaimed, and the per-kind cap check.
//!
//! Pure. Classes follow 7.5/10.2: the cheapest-to-rebuild data goes first, shared tool caches last.

use std::collections::HashMap;

use crate::resources::kinds::SiteKind;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub id: i64,
    pub kind: SiteKind,
    pub bytes: u64,
    pub age_secs: i64,
}

/// Reclaim class of a kind: lower goes first. Kinds outside the list sort after the last class.
pub fn class_of(kind: SiteKind) -> u8 {
    match kind {
        SiteKind::Scratch | SiteKind::StagedBin => 1,
        SiteKind::CargoTargetBranch => 2,
        SiteKind::TargetInWorktree => 3,
        SiteKind::NodeModules => 4,
        SiteKind::WorktreeBranch => 5,
        SiteKind::WorktreeRun => 6,
        SiteKind::ToolCache => 7,
        _ => 8,
    }
}

/// Class first, then the oldest, then the biggest; the id keeps the order deterministic.
pub fn order(mut cands: Vec<Candidate>) -> Vec<Candidate> {
    cands.sort_by(|a, b| {
        class_of(a.kind)
            .cmp(&class_of(b.kind))
            .then(b.age_secs.cmp(&a.age_secs))
            .then(b.bytes.cmp(&a.bytes))
            .then(a.id.cmp(&b.id))
    });
    cands
}

/// Size ceilings by kind. The total of a (kind, scope) pair is compared with the kind's cap.
#[derive(Clone, Debug, Default)]
pub struct CapTable {
    pub per_kind: HashMap<SiteKind, u64>,
}

impl CapTable {
    /// The spec's default cap of every kind that has one.
    pub fn from_defaults() -> Self {
        let mut per_kind = HashMap::new();
        for kind in ALL_KINDS {
            if let Some(cap) = kind.default_cap_bytes() {
                per_kind.insert(kind, cap);
            }
        }
        Self { per_kind }
    }
}

const ALL_KINDS: [SiteKind; 22] = [
    SiteKind::WorktreeRun,
    SiteKind::TargetInWorktree,
    SiteKind::WorktreeBranch,
    SiteKind::CargoTargetBranch,
    SiteKind::TargetPool,
    SiteKind::LegacyTarget,
    SiteKind::ToolCache,
    SiteKind::NodeModules,
    SiteKind::Db,
    SiteKind::Transcript,
    SiteKind::RunOutput,
    SiteKind::Log,
    SiteKind::Backup,
    SiteKind::StagedBin,
    SiteKind::Scratch,
    SiteKind::Archive,
    SiteKind::HeavyState,
    SiteKind::BrowserInstall,
    SiteKind::BrowserProfile,
    SiteKind::GitRef,
    SiteKind::Snapshot,
    SiteKind::Unclassified,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapBreach {
    pub kind: SiteKind,
    pub scope: Option<String>,
    pub bytes: u64,
    pub cap: u64,
}

/// Every (kind, scope) whose total is above the cap of its kind; sorted by kind then scope.
pub fn over_cap(sites: &[(SiteKind, Option<String>, u64)], caps: &CapTable) -> Vec<CapBreach> {
    let mut totals: HashMap<(SiteKind, Option<String>), u64> = HashMap::new();
    for (kind, scope, bytes) in sites {
        let total = totals.entry((*kind, scope.clone())).or_default();
        *total = total.saturating_add(*bytes);
    }
    let mut breaches: Vec<CapBreach> = totals
        .into_iter()
        .filter_map(|((kind, scope), bytes)| {
            let cap = *caps.per_kind.get(&kind)?;
            (bytes > cap).then_some(CapBreach {
                kind,
                scope,
                bytes,
                cap,
            })
        })
        .collect();
    breaches.sort_by(|a, b| (a.kind.as_str(), &a.scope).cmp(&(b.kind.as_str(), &b.scope)));
    breaches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: i64, kind: SiteKind, bytes: u64, age_secs: i64) -> Candidate {
        Candidate {
            id,
            kind,
            bytes,
            age_secs,
        }
    }

    #[test]
    fn order_follows_the_class_list_then_oldest_then_biggest() {
        let ordered = order(vec![
            cand(1, SiteKind::ToolCache, 9, 900),
            cand(2, SiteKind::WorktreeRun, 9, 900),
            cand(3, SiteKind::WorktreeBranch, 9, 900),
            cand(4, SiteKind::NodeModules, 9, 900),
            cand(5, SiteKind::TargetInWorktree, 9, 900),
            cand(6, SiteKind::CargoTargetBranch, 5, 100),
            cand(7, SiteKind::CargoTargetBranch, 5, 200),
            cand(8, SiteKind::CargoTargetBranch, 50, 200),
            cand(9, SiteKind::StagedBin, 1, 1),
            cand(10, SiteKind::Scratch, 1, 1),
        ]);
        let ids: Vec<i64> = ordered.iter().map(|c| c.id).collect();
        // Class 1 ties break by id; class 2: oldest first, then biggest.
        assert_eq!(ids, vec![9, 10, 8, 7, 6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn over_cap_reports_a_kind_total_above_its_cap() {
        const GIB: u64 = 1 << 30;
        let caps = CapTable::from_defaults();
        let sites = vec![
            (SiteKind::CargoTargetBranch, Some("p".to_owned()), 20 * GIB),
            (SiteKind::CargoTargetBranch, Some("p".to_owned()), 10 * GIB),
            (SiteKind::CargoTargetBranch, Some("q".to_owned()), 24 * GIB),
            (SiteKind::Db, None, 500 * GIB),
        ];
        let breaches = over_cap(&sites, &caps);
        assert_eq!(
            breaches,
            vec![CapBreach {
                kind: SiteKind::CargoTargetBranch,
                scope: Some("p".to_owned()),
                bytes: 30 * GIB,
                cap: 25 * GIB,
            }]
        );
    }
}
