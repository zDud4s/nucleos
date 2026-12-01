//! What a run is handed to start from: `Provisioning` and its payloads (`JobNode`, `JobItem`,
//! `Correction`, `TreeWorktree`), and `no_room_on_disk`, the room a new checkout needs.

use super::*;

/// One node of a job: which job it belongs to, what part it plays, and the worktree it inherits.
///
/// A node carries the worktree rather than provisioning one, which is the whole reason a job can
/// exceed a single context window — each node starts with a fresh window and picks up the previous
/// one's work from the disk it shares.
pub struct JobNode {
    pub job_id: i64,
    /// `plan` | `implement` | `review`. Never `gate`: the gate is a subprocess, not a run.
    pub stage: String,
    pub worktree_path: String,
    pub branch: String,
    /// The queue position of the item this node implements, or `None` for a node with no item (plan,
    /// replan, review). Read for the llm-router's request, which names what already failed the item.
    pub item_ordinal: Option<usize>,
    /// The tools and directories this node was resolved to by `job.rs`, recorded in `run_loadout`
    /// here before the CLI starts. `None` launches with the box's fixed tools and no row.
    pub loadout: Option<crate::loadout::RunTools>,
    /// What the node's launcher asked of the router (M4 C2). `Default` is "route as before".
    pub launch: NodeLaunchRoute,
}

/// What a run is handed to start from, when it is handed anything at all.
///
/// **An enum and not two `Option`s, because the two are mutually exclusive and the type should say
/// so.** A pair of options admits both-at-once, and the code would resolve that combination
/// silently rather than refuse it: the node arm would win the worktree, so the conflict would be
/// staged inside a JOB's tree — on the job's branch, over whatever the previous node left there.
/// Nothing would report it. Clippy asking for fewer arguments is what sent this looking; the
/// combination it removes is the reason it stayed.
pub(super) enum Provisioning {
    /// One node of a job, inside the worktree the job already owns. Boxed: it is far the largest
    /// variant, and the others would otherwise each pay for its size.
    Node(Box<JobNode>),
    /// A conflict resolution: a worktree of its own, born on the merge's target, with the conflict
    /// already staged in it.
    Resolution(Resolution),
    /// One item of a job, in a worktree of its own.
    ///
    /// Modelled on `Resolution` and NOT on the standalone arm, and the difference is the base. A
    /// standalone run's tree is born wherever the project checkout stands, which for an item is the
    /// wrong commit: an item whose dependency has just landed on the job's branch would start
    /// without that work, and the dependency graph would be decorative.
    Item(JobItem),
    /// A correction run: a worktree of its own, born on the `fix/` branch the post-merge gate
    /// prepared. Standalone for the gate and the slot, `Item`-like only for the base.
    Correction(Correction),
    /// A run of a tree job, inside the worktree its branch already owns. Like `Node` it brings no
    /// tree, slot or `worktrees` row (the tree job's own bookkeeping owns the checkout), but unlike
    /// `Node` it carries no job identity, so the old job chain never sees the run.
    Tree(TreeWorktree),
}

/// The worktree a tree job's run works in, already made and owned by the tree job.
pub struct TreeWorktree {
    pub worktree_path: String,
    pub branch: String,
    /// What the node's launcher asked of the router, as for [`JobNode::launch`]. `Default` is
    /// "route as before". A tree node carries no stage, so the router query names none.
    pub launch: NodeLaunchRoute,
}

/// A correction run about to be given a tree of its own (F3-4, §6.2 D4 of the correction spec).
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
    /// Where this item's tree is born: the tip of the job's branch as the last gate left it.
    ///
    /// Named and not `Option`, because there is no honest default. `None` would mean the project
    /// checkout's HEAD, which is `master` — a commit that has none of this job's work in it.
    pub base: String,
    /// The tools and directories this item's node was resolved to by `job.rs`, recorded in
    /// `run_loadout` here before the CLI starts. `None` launches with the box's fixed tools and
    /// no row.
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

    /// What the launcher asked of the router: a job node's and a tree node's carry one, every
    /// other provisioning routes as before.
    pub(super) fn launch(&self) -> Option<&NodeLaunchRoute> {
        match self {
            Self::Node(node) => Some(&node.launch),
            Self::Tree(tree) => Some(&tree.launch),
            Self::Resolution(_) | Self::Item(_) | Self::Correction(_) => None,
        }
    }

    /// Whether this provisioning gets a checkout of its own — and therefore a concurrency slot, a
    /// `worktrees` row, and a share of the disk.
    ///
    /// **The house rule, in one place.** `Node` and `Tree` are the exceptions, and they are the
    /// exceptions because they get no tree: they work inside the one their job already owns, and
    /// charging them a second slot would have a five-item job refuse itself at the second item.
    /// Everything else — a standalone run, a resolution, an item — brings a tree and pays for it.
    pub(super) fn owns_a_tree(&self) -> bool {
        !matches!(self, Self::Node(_) | Self::Tree(_))
    }
}

/// How little room may be left on a project's volume before this refuses to open another checkout.
///
/// Five gibibytes by default, and the number is a floor rather than a model of what a checkout
/// costs. A model would have to know the project: this repository's `target/` runs to fifteen
/// gigabytes and a Go project's build cache is a rounding error, and the daemon has no honest way to
/// tell before building. What a floor says is narrower and true — below this, the machine is nearly
/// full and starting another build is how it fills.
///
/// `NUCLEOS_MIN_FREE_DISK_GB` overrides it, and `0` switches it off for somebody who knows their
/// volume better than this does.
pub(super) const MIN_FREE_DISK_GB: u64 = 5;

/// Whether the volume that would hold this project's worktrees is too full to open another one.
///
/// A **check** and not a reservation, which is the whole of the design. A reservation needs a number
/// for what a checkout will cost, that number is per-project and unknowable in advance, and a model
/// carrying it would age on its own — measured once against one repository and then quietly wrong.
/// This reads the volume each time and answers about now.
///
/// A reading that fails is not a refusal. The primitive is a platform call against an already
/// mounted volume; when it cannot answer, refusing would stop all autonomous work on a machine whose
/// disk is probably fine, and the health probe already reports the same fact where somebody can see
/// it.
pub(super) async fn no_room_on_disk(project_root: &std::path::Path) -> Option<String> {
    let floor = std::env::var("NUCLEOS_MIN_FREE_DISK_GB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(MIN_FREE_DISK_GB)
        .saturating_mul(1024 * 1024 * 1024);
    if floor == 0 {
        return None;
    }

    let root = project_root.to_path_buf();
    let available =
        tokio::task::spawn_blocking(move || crate::health::free_space_for_worktrees(&root))
            .await
            .ok()?
            .ok()?;

    (available < floor).then(|| {
        format!(
            "only {} MiB free where this project's worktrees live, and a new checkout needs at \
             least {} MiB",
            available / (1024 * 1024),
            floor / (1024 * 1024)
        )
    })
}
