//! What a run is handed to start from: `Provisioning` and its payloads (`JobNode`, `JobItem`,
//! `Correction`, `TreeWorktree`).

use super::*;

/// One node of a job: which job it belongs to, what part it plays, and the worktree it inherits.
pub struct JobNode {
    pub job_id: i64,
    /// `plan` | `implement` | `review`. Never `gate`: the gate is a subprocess, not a run.
    pub stage: String,
    pub worktree_path: String,
    pub branch: String,
    /// The queue position of the item this node implements, or `None` for a node with no item
    /// (plan, replan, review).
    pub item_ordinal: Option<usize>,
    /// The tools and directories this node was resolved to by `job.rs`, recorded in `run_loadout`
    /// here before the CLI starts.
    pub loadout: Option<crate::loadout::RunTools>,
    /// What the node's launcher asked of the router. `Default` is "route as before".
    pub launch: NodeLaunchRoute,
}

/// What a run is handed to start from, when it is handed anything at all.
///
/// An enum and not two `Option`s because the variants are mutually exclusive: a pair would admit
/// both at once and silently stage a conflict inside a job's tree.
pub(super) enum Provisioning {
    /// One node of a job, inside the worktree the job already owns. Boxed: it is far the largest
    /// variant, and the others would otherwise each pay for its size.
    Node(Box<JobNode>),
    /// A conflict resolution: a worktree of its own, born on the merge's target, with the conflict
    /// already staged in it.
    Resolution(Resolution),
    /// One item of a job, in a worktree of its own. Modelled on `Resolution` and NOT on the
    /// standalone arm: its tree is born on the tip of the job's branch, not where the project
    /// checkout stands, so work a dependency just landed is in it.
    Item(JobItem),
    /// A correction run: a worktree of its own, born on the `fix/` branch the post-merge gate
    /// prepared. Standalone for the gate and the slot, `Item`-like only for the base.
    Correction(Correction),
    /// A run of a tree job, inside the worktree its branch already owns. Like `Node` it brings no
    /// tree, slot or `worktrees` row, but it carries no job identity.
    Tree(TreeWorktree),
}

/// The worktree a tree job's run works in, already made and owned by the tree job.
pub struct TreeWorktree {
    pub worktree_path: String,
    pub branch: String,
    /// What the node's launcher asked of the router, as for [`JobNode::launch`].
    pub launch: NodeLaunchRoute,
}

pub struct Correction {
    /// The `fix/` branch the tree is born on, whose first commit is the revert of the revert.
    pub base: String,
}

/// One item of a job, about to be given a tree of its own.
pub struct JobItem {
    pub job_id: i64,
    pub item_id: i64,
    /// `plan` | `implement` | `review`, as [`JobNode::stage`].
    pub stage: String,
    /// Where this item's tree is born: the tip of the job's branch as the last gate left it. Not an
    /// `Option`: the project checkout's HEAD has none of this job's work.
    pub base: String,
    /// The tools and directories this item's node was resolved to by `job.rs`, recorded in
    /// `run_loadout` here before the CLI starts.
    pub loadout: Option<crate::loadout::RunTools>,
}

impl Provisioning {
    pub(super) fn node(&self) -> Option<&JobNode> {
        match self {
            Self::Node(node) => Some(node.as_ref()),
            Self::Resolution(_) | Self::Item(_) | Self::Correction(_) | Self::Tree(_) => None,
        }
    }

    pub(super) fn resolution(&self) -> Option<&Resolution> {
        match self {
            Self::Resolution(resolution) => Some(resolution),
            Self::Node(_) | Self::Item(_) | Self::Correction(_) | Self::Tree(_) => None,
        }
    }

    pub(super) fn item(&self) -> Option<&JobItem> {
        match self {
            Self::Item(item) => Some(item),
            Self::Node(_) | Self::Resolution(_) | Self::Correction(_) | Self::Tree(_) => None,
        }
    }

    pub(super) fn correction(&self) -> Option<&Correction> {
        match self {
            Self::Correction(correction) => Some(correction),
            Self::Node(_) | Self::Resolution(_) | Self::Item(_) | Self::Tree(_) => None,
        }
    }

    pub(super) fn tree(&self) -> Option<&TreeWorktree> {
        match self {
            Self::Tree(tree) => Some(tree),
            Self::Node(_) | Self::Resolution(_) | Self::Item(_) | Self::Correction(_) => None,
        }
    }

    /// What the launcher asked of the router: a job node's and a tree node's carry one, every other
    /// provisioning routes as before.
    pub(super) fn launch(&self) -> Option<&NodeLaunchRoute> {
        match self {
            Self::Node(node) => Some(&node.launch),
            Self::Tree(tree) => Some(&tree.launch),
            Self::Resolution(_) | Self::Item(_) | Self::Correction(_) => None,
        }
    }

    /// Whether this provisioning gets a checkout of its own — and therefore a concurrency slot, a
    /// `worktrees` row, and a share of the disk. `Node` and `Tree` work inside their job's tree and
    /// must not be charged a second slot.
    pub(super) fn owns_a_tree(&self) -> bool {
        !matches!(self, Self::Node(_) | Self::Tree(_))
    }
}
