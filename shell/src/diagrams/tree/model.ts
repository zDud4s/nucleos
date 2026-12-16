/**
 * The living tree, as pure data: hierarchy from the work nodes, paint from the BRANCH state.
 * A node is not a branch (its close is deferred), so a node's own status never picks a colour.
 */
import type { ProjectStates, StateMachine } from "../../data/project-states";
import { effectiveState, type StateKey } from "../common/encoding";
import type { JobBranch, Ladder, NodeTree, OpenDecision, TreeJob, WorkNode } from "./data";

/**
 * Every branch state the engine has (`BRANCH_STATES` in core/src/tree_job/model.rs, plus the docs
 * layer's `done`) and its hue. A test reads the Rust list and fails when one is missing here.
 */
export const BRANCH_HUE: Readonly<Record<string, StateKey>> = {
  queued: "neutral",
  open: "neutral",
  building: "running",
  gating: "running",
  reviewing: "running",
  fixing: "red",
  red: "red",
  green: "neutral",
  merged: "done",
  done: "done",
  parked: "neutral",
  dropped: "cancelled",
};

const WORKING = new Set(["building", "gating", "reviewing", "fixing"]);
const SETTLED = new Set(["merged", "done", "dropped"]);
const FINAL_FIX = new Set(["requested", "running", "parked"]);
/** A working branch with no recorded progress for this long is stuck. */
export const STUCK_AFTER_MS = 60 * 60 * 1000;
/** How long a parked question waits before its default is taken. */
export const DEADLINE_MS = 2 * 60 * 60 * 1000;

export type WaitReason = "decision" | "waits_for" | "after" | "pending start" | "merge queue" | "final verification";

export interface LaneEvent {
  at: number;
  label: string;
}

export interface TreeNodeModel {
  /** The work node id, or `branch:<name>` for a branch that has no node yet. */
  key: string;
  nodeId: string | null;
  parentKey: string | null;
  label: string;
  branch: JobBranch | null;
  state: StateKey;
  /** The one state word under the node: the wait reason when it waits, else the branch state. */
  word: string;
  wait: WaitReason | null;
  waitDetail: string | null;
  working: boolean;
  decision: OpenDecision | null;
  ladder: Ladder | null;
  /** Epoch ms of the fork, of the settle (null while live) and of the last recorded progress. */
  startAt: number | null;
  endAt: number | null;
  progressAt: number | null;
  events: LaneEvent[];
}

export function msOf(at: string | null | undefined): number | null {
  if (!at) return null;
  const ms = Date.parse(at);
  return Number.isFinite(ms) ? ms : null;
}

/** Each round reads `gate ✕ n tests` then `fix k/N`; green gates and reviews are not events. */
export function laneEvents(branch: JobBranch): LaneEvent[] {
  const out: LaneEvent[] = [];
  const add = (at: string | undefined, label: string) => {
    const ms = msOf(at);
    if (ms !== null) out.push({ at: ms, label });
  };
  for (const gate of branch.gates ?? []) {
    if (gate.verdict !== "red") continue;
    const n = gate.failed_tests?.length ?? 0;
    add(gate.at, n === 0 ? "gate ✕" : `gate ✕ ${n} ${n === 1 ? "test" : "tests"}`);
  }
  for (const fix of branch.fix_attempts ?? []) add(fix.at, `fix ${fix.k}/${fix.cap}`);
  add(branch.rescue?.at, "rescue");
  return out.sort((a, b) => a.at - b.at);
}

function timesOf(branch: JobBranch | null, node: WorkNode | undefined, events: LaneEvent[]) {
  const facts = [
    ...events.map((e) => e.at),
    ...(branch?.gates ?? []).map((g) => msOf(g.at)),
    ...(branch?.reviews ?? []).map((r) => msOf(r.at)),
    msOf(node?.updated_at),
  ].filter((ms): ms is number => ms !== null);
  const startAt = msOf(node?.created_at) ?? (facts.length > 0 ? Math.min(...facts) : null);
  const settled = branch !== null && SETTLED.has(branch.state);
  const last = facts.length > 0 ? Math.max(...facts) : null;
  const endAt = settled
    ? (msOf(branch.merged_at) ?? msOf(branch.dropped_at) ?? msOf(node?.closed_at) ?? last)
    : null;
  const progress = startAt === null ? facts : [...facts, startAt];
  return { startAt, endAt, progressAt: progress.length > 0 ? Math.max(...progress) : null };
}

/** The moment the 2h auto_default fires, or `null` when the daemon says nothing about the clock. */
export function deadlineOf(decision: OpenDecision | null): number | null {
  const end = msOf(decision?.deadline_at);
  if (end !== null) return end;
  const start = msOf(decision?.created_at);
  return start === null ? null : start + DEADLINE_MS;
}

/** `attempt k/N → next step`, in the daemon ladder's words. */
export function ladderLine({ fixes, fix_cap, rescued }: Ladder): string {
  const next = rescued ? "park" : fixes >= fix_cap ? "rescue" : "fix";
  return `attempt ${Math.min(fixes, fix_cap)}/${fix_cap} → ${next}`;
}

/** The arc: one tick per fix attempt, then the rescue tick. */
export function ladderTicks({ fixes, fix_cap, rescued }: Ladder): { phases: number; done: number } {
  return { phases: fix_cap + 1, done: rescued ? fix_cap + 1 : Math.min(fixes, fix_cap) };
}

/** The one state word on screen; a number stays when it is the meaning, and a wait names its cause. */
export function stepWord({ branch, word, wait, waitDetail, ladder }: TreeNodeModel): string {
  if ((wait === "waits_for" || wait === "after") && waitDetail !== null) return `${wait} ${waitDetail}`;
  if (wait === null && branch?.state === "fixing" && ladder !== null) {
    return `fix ${Math.min(ladder.fixes, ladder.fix_cap)}/${ladder.fix_cap}`;
  }
  if (wait === null && branch?.state === "parked") return `parked · ${branch.park?.reason || "cause not recorded"}`;
  return word;
}

function siblings(waits: string | string[] | null | undefined): string | null {
  if (waits === null || waits === undefined) return null;
  const list = Array.isArray(waits) ? waits : [waits];
  return list.length === 0 ? null : list.join(", ");
}

function waitOf(job: TreeJob, branch: JobBranch, decision: OpenDecision | null): [WaitReason | null, string | null] {
  if (decision !== null || branch.park?.decision_id) return ["decision", null];
  if (branch.state === "parked") {
    const on = siblings(branch.park?.waits_for);
    if (on !== null) return ["waits_for", on];
  }
  const pending = job.pending_starts.find((p) => p.name === branch.name);
  if (pending !== undefined) return ["pending start", pending.reason];
  if (branch.state === "queued" && job.waiting_after !== null) return ["after", job.waiting_after.tree ?? null];
  if (branch.state === "green" || (branch.merge_request_id && !SETTLED.has(branch.state))) {
    return ["merge queue", null];
  }
  return [null, null];
}

/** The ladder from the branch's own timed facts, else the job's summary of it. Nothing is guessed. */
function ladderOf(job: TreeJob, branch: JobBranch): Ladder | null {
  const sent = job.ladder?.[branch.name];
  const attempts = branch.fix_attempts ?? [];
  const cap = branch.fix_cap ?? attempts[attempts.length - 1]?.cap ?? sent?.fix_cap;
  if (cap === undefined || (attempts.length === 0 && !branch.rescue && sent === undefined)) return sent ?? null;
  return {
    fixes: attempts.length > 0 ? Math.max(...attempts.map((a) => a.k)) : (sent?.fixes ?? 0),
    fix_cap: cap,
    rescued: Boolean(branch.rescue) || (sent?.rescued ?? false),
  };
}

/** The merge link is blocked by a red branch or by an open conflict with its parent. */
export function linkBlocked({ state, branch }: TreeNodeModel): boolean {
  return state === "red" || Boolean(branch?.conflict_request_id && !SETTLED.has(branch.state));
}

type Paint = Omit<TreeNodeModel, "key" | "nodeId" | "parentKey" | "label">;

const PLAIN: Paint = {
  branch: null,
  state: "neutral",
  word: "",
  wait: null,
  waitDetail: null,
  working: false,
  decision: null,
  ladder: null,
  startAt: null,
  endAt: null,
  progressAt: null,
  events: [],
};

function branchNode(job: TreeJob, branch: JobBranch, node: WorkNode | undefined, now: number): Paint {
  const decision = job.open_decisions.find((d) => d.branch === branch.name) ?? null;
  const [wait, waitDetail] = waitOf(job, branch, decision);
  const events = laneEvents(branch);
  const times = timesOf(branch, node, events);
  const stuck = wait === null && times.progressAt !== null && now - times.progressAt > STUCK_AFTER_MS;
  return {
    branch,
    events,
    ...times,
    state: wait === "decision" ? "waiting" : effectiveState(BRANCH_HUE[branch.state] ?? "neutral", { stuck }),
    word: wait ?? branch.state,
    wait,
    waitDetail,
    working: WORKING.has(branch.state),
    decision,
    ladder: ladderOf(job, branch),
  };
}

/** The root owns no branch: it shows the tree-level waits, else the job state. */
function rootNode(job: TreeJob, node: WorkNode | undefined): Paint {
  const branches = Object.values(job.manifest.branches);
  const decision = job.open_decisions.find((d) => !d.branch || job.manifest.branches[d.branch] === undefined) ?? null;
  const finished = job.state === "finished";
  const verifying =
    !finished &&
    (FINAL_FIX.has(job.manifest.final_fix?.state ?? "") ||
      (branches.length > 0 && !job.manifest.landing && branches.every((b) => SETTLED.has(b.state))));
  const wait: WaitReason | null =
    decision !== null ? "decision" : job.waiting_after !== null ? "after" : verifying ? "final verification" : null;
  return {
    ...PLAIN,
    startAt: msOf(job.created_at) ?? msOf(node?.created_at),
    state: wait === "decision" ? "waiting" : finished ? "done" : "neutral",
    word: wait ?? job.state,
    wait,
    waitDetail: wait === "after" ? (job.waiting_after?.tree ?? null) : null,
    decision,
  };
}

/** Root → orchestrators → leaves. Branches without a node yet hang from their parent branch. */
export function buildTree(job: TreeJob, nodes: NodeTree, now: number = Date.now()): TreeNodeModel[] {
  const branches = Object.values(job.manifest.branches);
  const byNode = new Map(branches.filter((b) => b.node_id).map((b) => [b.node_id as string, b]));
  const known = new Set(nodes.nodes.map((n) => n.id));
  const keyOf = (b: JobBranch) => (b.node_id && known.has(b.node_id) ? b.node_id : `branch:${b.name}`);
  const out: TreeNodeModel[] = nodes.nodes.map((node) => {
    const root = node.id === job.root_node_id;
    const branch = byNode.get(node.id);
    const paint: Paint = root
      ? rootNode(job, node)
      : branch
        ? branchNode(job, branch, node, now)
        : { ...PLAIN, ...timesOf(null, node, []), endAt: msOf(node.closed_at) };
    return {
      ...paint,
      key: node.id,
      nodeId: node.id,
      parentKey: root ? null : (node.parent_id ?? job.root_node_id),
      label: branch?.name ?? node.title,
    };
  });
  for (const branch of branches) {
    if (branch.node_id && known.has(branch.node_id)) continue;
    const parent = branch.parent ? job.manifest.branches[branch.parent] : undefined;
    out.push({
      ...branchNode(job, branch, undefined, now),
      key: `branch:${branch.name}`,
      nodeId: branch.node_id ?? null,
      parentKey: parent ? keyOf(parent) : job.root_node_id,
      label: branch.name,
    });
  }
  return out;
}

/**
 * The extracted machine that describes branches, or `null`. The skeleton is never hand-drawn: when
 * the extractor has no such machine, nothing is drawn.
 */
export function branchMachine(states: ProjectStates | undefined): StateMachine | null {
  return states?.machines.find((m) => m.states.includes("gating") && m.states.includes("merged")) ?? null;
}
