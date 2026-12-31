//! Shared vocabulary of the resource manager: site kinds, owners, retention and the registration spec.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

/// What a write site is. The string form is what the ledger stores.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteKind {
    WorktreeRun,
    TargetInWorktree,
    WorktreeBranch,
    CargoTargetBranch,
    /// The incremental cargo target dirs of one tree, one per worktree.
    TreeTarget,
    TargetPool,
    LegacyTarget,
    ToolCache,
    NodeModules,
    Db,
    Transcript,
    RunOutput,
    Log,
    Backup,
    StagedBin,
    Scratch,
    Archive,
    HeavyState,
    BrowserInstall,
    BrowserProfile,
    GitRef,
    Snapshot,
    Unclassified,
}

impl SiteKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WorktreeRun => "worktree_run",
            Self::TargetInWorktree => "target_in_worktree",
            Self::WorktreeBranch => "worktree_branch",
            Self::CargoTargetBranch => "cargo_target_branch",
            Self::TreeTarget => "tree_target",
            Self::TargetPool => "target_pool",
            Self::LegacyTarget => "legacy_target",
            Self::ToolCache => "tool_cache",
            Self::NodeModules => "node_modules",
            Self::Db => "db",
            Self::Transcript => "transcript",
            Self::RunOutput => "run_output",
            Self::Log => "log",
            Self::Backup => "backup",
            Self::StagedBin => "staged_bin",
            Self::Scratch => "scratch",
            Self::Archive => "archive",
            Self::HeavyState => "heavy_state",
            Self::BrowserInstall => "browser_install",
            Self::BrowserProfile => "browser_profile",
            Self::GitRef => "git_ref",
            Self::Snapshot => "snapshot",
            Self::Unclassified => "unclassified",
        }
    }

    pub fn parse(s: &str) -> Option<SiteKind> {
        Some(match s {
            "worktree_run" => Self::WorktreeRun,
            "target_in_worktree" => Self::TargetInWorktree,
            "worktree_branch" => Self::WorktreeBranch,
            "cargo_target_branch" => Self::CargoTargetBranch,
            "tree_target" => Self::TreeTarget,
            "target_pool" => Self::TargetPool,
            "legacy_target" => Self::LegacyTarget,
            "tool_cache" => Self::ToolCache,
            "node_modules" => Self::NodeModules,
            "db" => Self::Db,
            "transcript" => Self::Transcript,
            "run_output" => Self::RunOutput,
            "log" => Self::Log,
            "backup" => Self::Backup,
            "staged_bin" => Self::StagedBin,
            "scratch" => Self::Scratch,
            "archive" => Self::Archive,
            "heavy_state" => Self::HeavyState,
            "browser_install" => Self::BrowserInstall,
            "browser_profile" => Self::BrowserProfile,
            "git_ref" => Self::GitRef,
            "snapshot" => Self::Snapshot,
            "unclassified" => Self::Unclassified,
            _ => return None,
        })
    }

    /// The retention a site of this kind gets without pressure. `Never` is for observed kinds only.
    pub fn default_retention(&self) -> Retention {
        let ttl = |secs, since| Retention::Ttl {
            after: Duration::from_secs(secs),
            since,
        };
        match self {
            Self::WorktreeRun => ttl(72 * HOUR, Since::OwnerEnded),
            Self::TargetInWorktree | Self::NodeModules | Self::TreeTarget => Retention::WithOwner,
            Self::WorktreeBranch | Self::CargoTargetBranch => ttl(HOUR, Since::OwnerEnded),
            Self::ToolCache => Retention::Cap {
                bytes: 20 * GIB,
                evict: Evict::Lru,
            },
            // 14 days is the daemon's transcript retention default; logs follow the same age.
            Self::Transcript | Self::RunOutput => ttl(14 * DAY, Since::OwnerEnded),
            Self::Log => ttl(14 * DAY, Since::LastUsed),
            // 7 daily plus 4 weekly backups.
            Self::Backup => Retention::Lru { keep: 11 },
            // The current one and one previous.
            Self::StagedBin | Self::BrowserInstall => Retention::Lru { keep: 2 },
            Self::Scratch => ttl(7 * DAY, Since::LastUsed),
            Self::BrowserProfile => ttl(7 * DAY, Since::OwnerEnded),
            Self::TargetPool
            | Self::LegacyTarget
            | Self::Db
            | Self::Archive
            | Self::HeavyState
            | Self::GitRef
            | Self::Snapshot
            | Self::Unclassified => Retention::Never,
        }
    }

    /// The default size ceiling of one site of this kind (or of the kind as a whole).
    pub fn default_cap_bytes(&self) -> Option<u64> {
        match self {
            Self::WorktreeRun => Some(40 * GIB),
            Self::TargetInWorktree => Some(15 * GIB),
            Self::WorktreeBranch => Some(60 * GIB),
            Self::CargoTargetBranch => Some(25 * GIB),
            Self::TargetPool => Some(30 * GIB),
            Self::NodeModules => Some(3 * GIB),
            Self::Transcript | Self::RunOutput | Self::Backup => Some(5 * GIB),
            Self::Log => Some(GIB),
            Self::StagedBin | Self::BrowserProfile => Some(2 * GIB),
            Self::Scratch => Some(GIB),
            Self::HeavyState => Some(200 * MIB),
            Self::BrowserInstall => Some(3 * GIB / 2),
            Self::Snapshot => Some(500 * MIB),
            // Tool caches differ per tool, so the registrar supplies the cap. A tree target holds
            // one dir per worktree and lives only as long as its tree.
            Self::ToolCache
            | Self::TreeTarget
            | Self::LegacyTarget
            | Self::Db
            | Self::Archive
            | Self::GitRef
            | Self::Unclassified => None,
        }
    }
}

/// The instant a time-to-live counts from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Since {
    Created,
    LastUsed,
    OwnerEnded,
}

/// Which entries a size cap drops first.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evict {
    Lru,
    Oldest,
}

/// Retention policy of a site, stored in the ledger as JSON text.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    Ttl { after: Duration, since: Since },
    Lru { keep: u32 },
    Cap { bytes: u64, evict: Evict },
    WithOwner,
    Never,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerKind {
    Run,
    Job,
    Item,
    Tree,
    Branch,
    Leaf,
    Project,
    System,
    ToolShared,
}

/// Who a site belongs to. For branch kinds the id is the directory leaf (`open::dir_leaf`).
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Owner {
    pub kind: OwnerKind,
    pub id: Option<String>,
}

/// Who created a site; stored as `nucleos`, `tool:<name>` or `unknown`.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Creator {
    Nucleos,
    Tool(String),
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteState {
    Live,
    Idle,
    Orphan,
    Reclaiming,
    Gone,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseWhy {
    OwnerEnded,
    Abandoned,
}

/// Everything needed to register one write site.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SiteSpec {
    pub kind: SiteKind,
    pub path: PathBuf,
    pub project_id: Option<String>,
    pub owner: Owner,
    pub created_by: Creator,
    pub cap_bytes: Option<u64>,
    pub retention: Retention,
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [SiteKind; 23] = [
        SiteKind::WorktreeRun,
        SiteKind::TargetInWorktree,
        SiteKind::WorktreeBranch,
        SiteKind::CargoTargetBranch,
        SiteKind::TreeTarget,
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

    #[test]
    fn every_kind_round_trips_through_str() {
        for kind in ALL {
            assert_eq!(SiteKind::parse(kind.as_str()), Some(kind));
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
        }
        assert_eq!(SiteKind::parse("nonsense"), None);
    }

    #[test]
    fn only_observed_kinds_may_have_retention_never() {
        let observed = [
            SiteKind::TargetPool,
            SiteKind::LegacyTarget,
            SiteKind::Db,
            SiteKind::GitRef,
            SiteKind::Snapshot,
            SiteKind::Archive,
            SiteKind::Unclassified,
            SiteKind::HeavyState,
        ];
        for kind in ALL {
            assert_eq!(
                kind.default_retention() == Retention::Never,
                observed.contains(&kind),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn retention_json_round_trips() {
        let policies = [
            Retention::Ttl {
                after: Duration::from_secs(HOUR),
                since: Since::OwnerEnded,
            },
            Retention::Lru { keep: 2 },
            Retention::Cap {
                bytes: GIB,
                evict: Evict::Oldest,
            },
            Retention::WithOwner,
            Retention::Never,
        ];
        for policy in policies {
            let json = serde_json::to_string(&policy).unwrap();
            assert_eq!(serde_json::from_str::<Retention>(&json).unwrap(), policy);
        }
    }

    #[test]
    fn default_caps_match_the_spec_table() {
        let cap = |kind: SiteKind| kind.default_cap_bytes();
        assert_eq!(cap(SiteKind::CargoTargetBranch), Some(25 * GIB));
        assert_eq!(cap(SiteKind::TargetInWorktree), Some(15 * GIB));
        assert_eq!(cap(SiteKind::StagedBin), Some(2 * GIB));
        assert_eq!(cap(SiteKind::Scratch), Some(GIB));
        assert_eq!(cap(SiteKind::TargetPool), Some(30 * GIB));
    }
}
