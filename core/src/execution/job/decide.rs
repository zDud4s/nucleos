//! The pure half: item and review states, `next_step`, and how a round closes. No database, no worktree, no subprocess.

use super::*;

/// Where one item of a job's queue has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    Pending,
    Running,
    /// The run finished cleanly but the gate has not measured it yet.
    Implemented,
    /// Gated green, or no gate is configured for this project.
    Passed,
    Failed,
    /// Somebody stopped this node. Apart from `Failed` because it is the difference between "the
    /// work broke" and "you stopped it", and the two read as opposite things in a feed.
    Cancelled,
    GateFailed,
    /// The gate said no and this item still has a retry to spend, so it is going round again.
    /// NOT terminal: the queue owes it another implement run. Never stored; `item_state_from` derives
    /// it from `gate_failed` plus the attempt count and the job's retry budget.
    GateRetriable,
    GateErrored,
    /// This item asked for a decision, so the job put it down and moved on.
    Skipped,
    /// The item's own branch is being merged into the job's branch.
    ///
    /// Arrives from `Implemented`; leaves for `Passed` (merged and gated green), `Conflicted`
    /// (git refused) or `Reverted` (merged and gated red). Not terminal.
    Merging,
    /// The merge stopped on a conflict, and the conflict is staged in the item's own tree.
    Conflicted,
    /// The gate went red and the reset of the job's branch is owed; a crash before the reset is
    /// finished by `Next::SettleRevert`. Leaves for `GateRetriable` if the item still has an attempt
    /// to spend, `GateFailed` if it does not.
    Reverted,
    /// The gate said no and the job's branch could not be put back, so the rejected work is still
    /// on it.
    RevertFailed,
    /// Never attempted, because something it depended on ended badly.
    Orphaned,
    /// Taken over by an item of a later round. Stored as [`STATUS_SUPERSEDED`].
    Superseded,
}

/// Every variant of [`ItemState`], for the tests that have to say something about all of them.
#[cfg(any(test, feature = "testkit"))]
pub(super) const EVERY_ITEM_STATE: [ItemState; 16] = [
    ItemState::Pending,
    ItemState::Running,
    ItemState::Implemented,
    ItemState::Passed,
    ItemState::Failed,
    ItemState::Cancelled,
    ItemState::GateFailed,
    ItemState::GateRetriable,
    ItemState::GateErrored,
    ItemState::Skipped,
    ItemState::Merging,
    ItemState::Conflicted,
    ItemState::Reverted,
    ItemState::RevertFailed,
    ItemState::Orphaned,
    ItemState::Superseded,
];

/// Whether the job still owes a review node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    NotWanted,
    Pending,
    Running,
    Done,
    /// Wanted, and not had, because no item of this round reached `passed`.
    Skipped,
    /// The round's first review failed on an API error a second attempt can get past, and it is
    /// owed again.
    Retry,
}

/// How a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Failed,
    /// Stopped on purpose, at either level: cancelling a run stops one node, cancelling a job stops
    /// the sequence. Both end the job — a stopped node leaves the tree holding edits no gate has
    /// measured, so the next item must not build on them — but neither is a failure of the work.
    Cancelled,
    GateFailed,
    GateErrored,
    /// Ran out of an allowance rather than out of work: the round ceiling here, the job's own budget
    /// once `brakes()` learns to read it.
    Stopped,
}

/// What the daemon should do next for a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Turn the sentence a job was asked with into a written brief, before anything is planned.
    SpawnSpec,
    SpawnPlan,
    /// The items to start now, by ordinal — **at most one** for a job without a team.
    SpawnImplement(Vec<usize>),
    RunGate {
        ordinal: usize,
    },
    /// Bring one item's branch into the job's, in the job's own checkout.
    MergeItem {
        ordinal: usize,
    },
    /// Finish taking a red item's work off the job's branch.
    SettleRevert {
        ordinal: usize,
    },
    /// Put an item down because something it depends on will never land.
    Orphan {
        ordinal: usize,
    },
    SpawnReview,
    /// Ask again now that this round's queue is empty: either for more work, or for "done".
    SpawnReplan,
    /// A node is in flight; nothing to do until it lands.
    Wait,
    Finish(Outcome),
}

/// What the last replan node concluded, once it has landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Replan {
    /// No replan node has landed for this round.
    #[default]
    NotYet,
    /// It said `{"done": true}` — the thing that knows the work says the work is over.
    Done,
}

/// Where a job is in its sequence of rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundState {
    /// Which round the queue in `JobView::items` belongs to, counting from 0 so that the plan node's
    /// items are round 0 and the first replan opens round 1.
    pub round: i64,
    /// The ceiling this job was given, already cut by `MAX_ROUNDS_CEILING` before it got here.
    pub max_rounds: i64,
    /// Consecutive rounds that added no new items.
    pub dry_rounds: i64,
    /// Whether a replan node is in flight right now.
    pub replanning: bool,
    /// What the last replan node said.
    pub replanned: Replan,
    /// Whether the current round queued no items of its own.
    pub round_added_nothing: bool,
    /// Whether a broken item may open another round instead of ending the job. True for a job the owner
    /// commissioned with an allowance, whose red gates and dead nodes are reverted before being marked;
    /// `GateErrored` is never reverted, so it still ends the job. Ending stays `gate_failed`.
    pub a_broken_item_may_go_round_again: bool,
}

impl Default for RoundState {
    /// A job of one round, which is every job that existed before this struct did.
    fn default() -> Self {
        Self {
            round: 0,
            max_rounds: 1,
            dry_rounds: 0,
            replanning: false,
            replanned: Replan::NotYet,
            round_added_nothing: false,
            a_broken_item_may_go_round_again: false,
        }
    }
}

/// How many rounds in a row may add nothing before the job calls itself finished.
pub const DRY_ROUNDS_TO_STOP: i64 = 2;

/// Everything the decision below needs to see, and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobView {
    /// Whether the job has a written brief, or is past the point of wanting one. True for any job that
    /// already planned, so jobs predating the spec node never get one spawned over work under way.
    pub specced: bool,
    /// Whether a spec node is in flight right now. Same reason `planning` exists beside `planned`:
    /// the brief does not exist in either case, and without this every tick would spawn a second
    /// spec node on top of the first.
    pub speccing: bool,
    /// Whether a plan node has already produced a queue. Distinct from `items` being empty, which
    /// is a planner that looked and found no work.
    pub planned: bool,
    /// Whether a plan node is in flight right now.
    pub planning: bool,
    /// Every item the job has ever queued, in ordinal order — **not** the current round's.
    pub items: Vec<ItemView>,
    pub review: ReviewState,
    pub rounds: RoundState,
    /// Whether a team directs this job — `jobs.team_id` being set, and nothing more.
    pub has_team: bool,
    /// How many of this job's items may be worked on at once — `teams.max_parallel`, or **1**. Never 0,
    /// or the batch would be empty while the queue still owed work.
    pub max_parallel: usize,
}

/// One item of the queue, as the decision below has to see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemView {
    pub state: ItemState,
    /// The global ordinals this item may not start before.
    pub depends_on: Vec<i64>,
    /// What the director said this item will touch.
    pub files: Vec<String>,
}

impl ItemView {
    /// A view of an item that waits for nobody and declares nothing, which is what a job without a
    /// team has.
    #[cfg(any(test, feature = "testkit"))]
    pub(super) fn plain(state: ItemState) -> Self {
        Self {
            state,
            depends_on: Vec::new(),
            files: Vec::new(),
        }
    }
}

/// What a queue that has to stop answers with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    Finish(Outcome),
    GateErrored,
}

/// PURE: the first item, in order, that halts the queue, and how.
///
/// `Failed` and `GateErrored` halt only a job without a team (a team's broken item sits in a tree of
/// its own), and `Failed` not where `may_go_round` licenses walking past it; `Cancelled` and
/// `RevertFailed` halt in every job.
pub fn queue_halt(items: &[ItemView], has_team: bool, may_go_round: bool) -> Option<(usize, Halt)> {
    let broken_item_ends_the_queue = !may_go_round;
    for (ordinal, item) in items.iter().enumerate() {
        match item.state {
            ItemState::Failed if !has_team && broken_item_ends_the_queue => {
                return Some((ordinal, Halt::Finish(Outcome::Failed)));
            }
            ItemState::Cancelled => return Some((ordinal, Halt::Finish(Outcome::Cancelled))),
            ItemState::GateErrored if !has_team => return Some((ordinal, Halt::GateErrored)),
            // Team or not: the job's branch still holds work the gate rejected, and carrying on
            // would build the rest of the queue on top of it.
            ItemState::RevertFailed => return Some((ordinal, Halt::Finish(Outcome::Stopped))),
            _ => {}
        }
    }
    None
}

/// Decides a job's next move from what is observable about it.
pub fn next_step(job: &JobView) -> Next {
    // First of all, before the failure short-circuit: an ending written while the branch may still
    // hold rejected work would hand that branch to a person as if it had been put back.
    if let Some(ordinal) = job
        .items
        .iter()
        .position(|i| i.state == ItemState::Reverted)
    {
        return Next::SettleRevert { ordinal };
    }
    // Failures first, and before the in-flight check: a chain with a broken item must stop even if
    // another node is still running, rather than spending budget on work about to be thrown away.
    if let Some((_, halt)) = queue_halt(
        &job.items,
        job.has_team,
        job.rounds.a_broken_item_may_go_round_again,
    ) {
        return Next::Finish(match halt {
            Halt::Finish(outcome) => outcome,
            Halt::GateErrored => Outcome::GateErrored,
        });
    }

    // Before the plan, because a queue built from a misread request is a queue every node after it
    // obeys. `specced` is true for any job that already planned, so this arm is unreachable for work
    // that predates the node — see `JobView::specced`.
    if !job.specced {
        return if job.speccing {
            Next::Wait
        } else {
            Next::SpawnSpec
        };
    }
    if !job.planned {
        return if job.planning {
            Next::Wait
        } else {
            Next::SpawnPlan
        };
    }
    // A planner that looked and found nothing. Only reachable on the first round: the queue is not
    // filtered by round, so once anything has been queued at all this is never empty again, and a
    // round that adds nothing shows up as `dry_rounds` rather than as an empty queue.
    if job.items.is_empty() {
        return Next::Finish(Outcome::Completed);
    }
    // Without a team the items share one tree, so anything running means wait; a team's items each
    // work in a checkout of their own and may overlap.
    if !job.has_team
        && job
            .items
            .iter()
            .any(|item| item.state == ItemState::Running)
    {
        return Next::Wait;
    }
    // A merge that has landed is measured before anything else moves. Ahead of the merge below, and
    // that order matters: an item's divergence from the job's branch grows with every minute it waits,
    // and the retry, the most expensive step here, has to absorb it. Draining what is in flight first
    // keeps that divergence small.
    if let Some(ordinal) = job
        .items
        .iter()
        .position(|item| item.state == ItemState::Merging)
    {
        return Next::RunGate { ordinal };
    }
    // Gate before starting the next item: on a shared worktree, letting item i+1 build on unmeasured
    // work means a later red gate cannot say which item broke it.
    if let Some(ordinal) = job
        .items
        .iter()
        .position(|item| item.state == ItemState::Implemented)
    {
        return if job.has_team {
            Next::MergeItem { ordinal }
        } else {
            Next::RunGate { ordinal }
        };
    }
    // A retriable item is work to do, found by the SAME positional search that finds a pending one,
    // so an earlier red-gated item outranks a later untouched one. Running the pending item first
    // would build it on a tree that still stands where the red gate left it, and the next gate could
    // not say which item broke it. `Conflicted` is work too: it owes a run in the checkout it has.
    if let Some(ordinal) = job.items.iter().position(|item| {
        item.state == ItemState::Pending
            && item.depends_on.iter().any(|dependency| {
                job.items
                    .get(*dependency as usize)
                    .is_some_and(|dependency| never_lands(dependency.state))
            })
    }) {
        return Next::Orphan { ordinal };
    }
    let batch = batch_of(job);
    if !batch.is_empty() {
        return Next::SpawnImplement(batch);
    }
    // Nothing could be started: either something is in flight and its landing will free the queue, or
    // the queue cannot move. The second ends `Stopped`, never `Completed`, because work is unstarted.
    if job
        .items
        .iter()
        .any(|item| item.state == ItemState::Running)
    {
        return Next::Wait;
    }
    if job
        .items
        .iter()
        .any(|item| item.state.claimable_as().is_some())
    {
        return Next::Finish(Outcome::Stopped);
    }

    // Two ways a round closes without being reviewed, and both are about not spending a run for
    // nothing. A replan that declared the work over closed a round that had already been reviewed
    // before it ran — a second review would re-read a branch nobody is going to change. And a round
    // that queued no items has no diff of its own to read.
    if job.rounds.replanned == Replan::Done || job.rounds.round_added_nothing {
        return close_the_round(job);
    }

    match job.review {
        // A review owed again is owed like one not yet had. See `ReviewState::Retry`.
        ReviewState::Pending | ReviewState::Retry => Next::SpawnReview,
        ReviewState::Running => Next::Wait,
        // A round in which nothing passed goes on exactly as it would have after its review: to
        // the replan, or to the ending. See `ReviewState::Skipped`.
        ReviewState::NotWanted | ReviewState::Done | ReviewState::Skipped => close_the_round(job),
    }
}

/// PURE: whether `next_step` answered what it did only because the round's review was skipped.
pub(super) fn the_skip_decided(view: &JobView) -> bool {
    view.review == ReviewState::Skipped
        && next_step(&JobView {
            review: ReviewState::Pending,
            ..view.clone()
        }) == Next::SpawnReview
}

/// Who the director gave this item to, in their own words, or `None`.
pub(super) async fn persona_for(pool: &SqlitePool, agent_id: Option<&str>) -> Option<String> {
    let agent_id = agent_id?;
    match crate::agent::get(pool, agent_id).await {
        Ok(Some(agent)) => Some(format!(
            "{}\n\nYou are `{}` on this job's team, and you were given the item below because your \
             speciality is {}.\n\n",
            agent.prompt, agent.name, agent.speciality
        )),
        Ok(None) => {
            tracing::warn!(
                agent_id,
                "a job item names an agent the catalogue does not have"
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                agent_id,
                "could not read the agent a job item was given to; it runs without its brief"
            );
            None
        }
    }
}

/// PURE: which items may be started right now, by ordinal, at most `max_parallel` of them.
///
/// The free slots of the project are NOT folded in: this is pure and the `INSERT` is the lock, so a
/// refused checkout just makes the batch come out smaller.
pub(super) fn batch_of(job: &JobView) -> Vec<usize> {
    batch_over(&job.items, job.max_parallel)
}

/// PURE: [`batch_of`] over a bare queue and a ceiling, for callers that hold no `JobView`.
///
/// A greedy fold by ordinal: each candidate needs all its dependencies `Passed`, no declared file held
/// by work in flight or by an earlier candidate of the batch, and room under the ceiling (counted with
/// what is already `Running`). A candidate never blocks itself, so a `Conflicted` item stays eligible.
pub fn batch_over(items: &[ItemView], ceiling: usize) -> Vec<usize> {
    let running = items
        .iter()
        .filter(|item| item.state == ItemState::Running)
        .count();
    let mut batch: Vec<usize> = Vec::new();
    let mut taken: Vec<&str> = Vec::new();

    for (ordinal, item) in items.iter().enumerate() {
        if batch.len() + running >= ceiling {
            break;
        }
        if item.state.claimable_as().is_none() {
            continue;
        }
        let landed = item.depends_on.iter().all(|dependency| {
            items
                .get(*dependency as usize)
                .is_some_and(|dependency| dependency.state == ItemState::Passed)
        });
        if !landed {
            continue;
        }
        let clashes = item.files.iter().any(|file| {
            taken.contains(&file.as_str())
                || items.iter().enumerate().any(|(other, mate)| {
                    other != ordinal && holds_paths(mate.state) && mate.files.contains(file)
                })
        });
        if clashes {
            continue;
        }
        taken.extend(item.files.iter().map(String::as_str));
        batch.push(ordinal);
    }
    batch
}

/// PURE: whether an item in this state has a claim on the paths it declared: from the node starting to
/// write until the merge has landed or been taken back. `Passed` and terminal states own nothing.
pub(super) fn holds_paths(state: ItemState) -> bool {
    matches!(
        state,
        ItemState::Running | ItemState::Merging | ItemState::Conflicted | ItemState::Implemented
    )
}

/// PURE: whether an item in this state will never contribute its work.
///
/// Wider than "failed": `Skipped` is in it, so an item waiting on a skipped one is orphaned, though a
/// skipped item alone still ends the job `completed`.
pub fn never_lands(state: ItemState) -> bool {
    matches!(
        state,
        ItemState::Failed
            | ItemState::GateFailed
            | ItemState::GateErrored
            | ItemState::Cancelled
            | ItemState::Skipped
            | ItemState::Orphaned
            // The gate said no and the branch could not be put back: nothing of it lands.
            | ItemState::RevertFailed
            // Its own work never lands: the item that took it over is a different item.
            | ItemState::Superseded
    )
}

/// PURE: what happens when a round's queue is spent and its review has been had.
///
/// A one-round job takes the plain `ending` path, so rounds stay inert until asked for.
pub(super) fn close_the_round(job: &JobView) -> Next {
    if job.rounds.max_rounds <= 1 {
        return Next::Finish(ending(job));
    }
    // An unhappy ending ends the job whatever the rounds say. The branch carries work the gate
    // rejected, and another round would build on top of it — which is the one thing the per-item
    // revert exists to stop happening WITHIN a round, and it does not stop being true across them.
    if let Some(outcome) = failed_ending(job) {
        let go_round_again = matches!(outcome, Outcome::GateFailed | Outcome::Failed)
            && job.rounds.a_broken_item_may_go_round_again
            && job.rounds.round + 1 < job.rounds.max_rounds
            && job.rounds.dry_rounds < DRY_ROUNDS_TO_STOP;
        if !go_round_again {
            return Next::Finish(outcome);
        }
        // The in-flight check that the happy path gets below, and it is needed here for the same
        // reason: between spawning a replan and its items landing the queue is unchanged, so
        // without this every tick would spawn another one.
        return if job.rounds.replanning {
            Next::Wait
        } else {
            Next::SpawnReplan
        };
    }

    // The replan declared itself done. The cheapest ending there is, and the most trustworthy:
    // the node that just looked at the work is the one saying the work is over.
    if job.rounds.replanned == Replan::Done {
        return Next::Finish(Outcome::Completed);
    }
    if job.rounds.replanning {
        return Next::Wait;
    }
    // It dried up. Ahead of the ceiling deliberately: both stop the job, and this one is the
    // reading a person can act on — `completed` here means "there was nothing left", where the
    // ceiling below means "there may well have been".
    if job.rounds.dry_rounds >= DRY_ROUNDS_TO_STOP {
        return Next::Finish(Outcome::Completed);
    }
    // Out of rounds. `round` counts from 0, so the round that closes is `round + 1` of them.
    if job.rounds.round + 1 >= job.rounds.max_rounds {
        return Next::Finish(Outcome::Stopped);
    }
    Next::SpawnReplan
}

/// PURE: how a job that ran its whole queue ended.
///
/// One bad item anywhere decides it. `Skipped` items do not count: they are proposals for a person.
pub(super) fn ending(job: &JobView) -> Outcome {
    failed_ending(job).unwrap_or(Outcome::Completed)
}

/// PURE: the unhappy ending this queue carries, or `None` if it carries none.
///
/// The one place the precedence is written, worst first: `RevertFailed`, `GateErrored` (silence beats a
/// verdict), `Failed`, `GateFailed`, then `Orphaned` (which only exists beside one of the others).
pub(super) fn failed_ending(job: &JobView) -> Option<Outcome> {
    failed_ending_of(&job.items)
}

/// PURE: [`failed_ending`] over a bare queue, for callers that hold no `JobView`.
pub fn failed_ending_of(items: &[ItemView]) -> Option<Outcome> {
    if items
        .iter()
        .any(|item| item.state == ItemState::RevertFailed)
    {
        return Some(Outcome::Stopped);
    }
    if items
        .iter()
        .any(|item| item.state == ItemState::GateErrored)
    {
        return Some(Outcome::GateErrored);
    }
    if items.iter().any(|item| item.state == ItemState::Failed) {
        return Some(Outcome::Failed);
    }
    if items.iter().any(|item| item.state == ItemState::GateFailed) {
        return Some(Outcome::GateFailed);
    }
    if items.iter().any(|item| item.state == ItemState::Orphaned) {
        return Some(Outcome::Failed);
    }
    None
}

impl Outcome {
    /// The `jobs.status` this outcome is stored as.
    pub fn as_status(self) -> &'static str {
        match self {
            Outcome::Completed => "completed",
            Outcome::Failed => "failed",
            Outcome::Cancelled => STATUS_CANCELLED,
            Outcome::GateFailed => "gate_failed",
            Outcome::GateErrored => "gate_errored",
            Outcome::Stopped => STATUS_STOPPED,
        }
    }
}

/// PURE: what an item's row means, read as the three numbers it takes to mean anything.
pub fn item_state_from(status: &str, gate_attempts: i64, gate_retries: i64) -> ItemState {
    match status {
        "running" => ItemState::Running,
        "implemented" => ItemState::Implemented,
        "passed" => ItemState::Passed,
        "failed" => ItemState::Failed,
        STATUS_CANCELLED => ItemState::Cancelled,
        // `<=` and not `<`: the budget is EXTRA implement runs, and the attempt that has just been
        // counted is the one being answered. One attempt against a budget of one is the first red
        // gate of a job allowed one retry, which is exactly the case the retry exists for.
        "gate_failed" if gate_attempts <= gate_retries => ItemState::GateRetriable,
        "gate_failed" => ItemState::GateFailed,
        "gate_errored" => ItemState::GateErrored,
        STATUS_SKIPPED => ItemState::Skipped,
        STATUS_SUPERSEDED => ItemState::Superseded,
        // The states of parallel items. These rows ARE written now, and they stay listed on
        // purpose: the `_ =>` below would take any of them for `pending` and hand the item back
        // to the queue as work nobody had started.
        "merging" => ItemState::Merging,
        "conflicted" => ItemState::Conflicted,
        "reverted" => ItemState::Reverted,
        "revert_failed" => ItemState::RevertFailed,
        "orphaned" => ItemState::Orphaned,
        // An unrecognised item status is treated as still to do rather than as done. Erring toward
        // "not finished" costs a repeated item; erring the other way silently skips work the job
        // was created to perform and reports it complete.
        _ => ItemState::Pending,
    }
}

impl ItemState {
    /// PURE: the `job_nodes.status` a startable item is sitting in, or `None` if it is not startable.
    pub fn claimable_as(self) -> Option<&'static str> {
        match self {
            ItemState::Pending => Some("pending"),
            ItemState::GateRetriable => Some("gate_failed"),
            // The resolution node's claim; this function is one half of a pair kept against `item_state_from`.
            ItemState::Conflicted => Some("conflicted"),
            // `Merging` and `Reverted` are steps the driver takes, not nodes anybody spawns, and
            // `Orphaned` and `RevertFailed` are terminal.
            ItemState::Running
            | ItemState::Implemented
            | ItemState::Passed
            | ItemState::Failed
            | ItemState::Cancelled
            | ItemState::GateFailed
            | ItemState::GateErrored
            | ItemState::Skipped
            | ItemState::Merging
            | ItemState::Reverted
            | ItemState::RevertFailed
            | ItemState::Orphaned
            | ItemState::Superseded => None,
        }
    }
}

/// Whether a run status means a node is still a job's to wait for.
pub(super) fn node_in_flight(status: &str) -> bool {
    matches!(status, "running" | "awaiting_approval")
}

/// The statuses that stand in front of a stage rather than replacing it.
pub(super) fn is_paused(status: &str) -> bool {
    matches!(status, "waiting" | STATUS_AWAITING_APPROVAL)
}
