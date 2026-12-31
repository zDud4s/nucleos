//! The order in which due sites are reclaimed.
//!
//! Pure. Classes follow 7.5/10.2: the cheapest-to-rebuild data goes first, shared tool caches last.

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
        SiteKind::CargoTargetBranch | SiteKind::TreeTarget => 2,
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
}
