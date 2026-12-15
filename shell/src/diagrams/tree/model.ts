/**
 * The living tree, as pure data: hierarchy from the work nodes, paint from the BRANCH state.
 * A node is not a branch (its close is deferred), so a node's own status never picks a colour.
 */
import type { ProjectStates, StateMachine } from "../../data/project-states";
import type { StateKey } from "../common/encoding";
import type { JobBranch, Ladder, NodeTree, OpenDecision, TreeJob } from "./data";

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
const RESCUED = /after (\d+) automatic fixes and a rescue run/i;

export type WaitReason = "decision" | "waits_for" | "after" | "pending start" | "merge queue" | "final verification";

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

/**
 * The daemon's ladder when it sends one. Without it, the only count it states in words is the one
 * in the question it parks on after the rescue run; nothing else is guessed.
 */
function ladderOf(job: TreeJob, branch: JobBranch, decision: OpenDecision | null): Ladder | null {
  const sent = job.ladder?.[branch.name];
  if (sent !== undefined) return sent;
  const hit = RESCUED.exec(decision?.question ?? branch.park?.question ?? "");
  return hit === null ? null : { fixes: Number(hit[1]), fix_cap: Number(hit[1]), rescued: true };
}

/** The merge link is blocked by a red branch or by an open conflict with its parent. */
export function linkBlocked({ state, branch }: TreeNodeModel): boolean {
  return state === "red" || Boolean(branch?.conflict_request_id && !SETTLED.has(branch.state));
}

function branchNode(job: TreeJob,branch: JobBranch): Omit<TreeNodeModel, "key" | "nodeId" | "parentKey" | "label"> {
  const decision = job.open_decisions.find((d) => d.branch === branch.name) ?? null;
  const [wait, waitDetail] = waitOf(job, branch, decision);
  return {
    branch,
    state: wait === "decision" ? "waiting" : (BRANCH_HUE[branch.state] ?? "neutral"),
    word: wait ?? branch.state,
    wait,
    waitDetail,
    working: WORKING.has(branch.state),
    decision,
    ladder: ladderOf(job, branch, decision),
  };
}

/** The root owns no branch: it shows the tree-level waits, else the job state. */
function rootNode(job: TreeJob): Omit<TreeNodeModel, "key" | "nodeId" | "parentKey" | "label"> {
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
    branch: null,
    state: wait === "decision" ? "waiting" : finished ? "done" : "neutral",
    word: wait ?? job.state,
    wait,
    waitDetail: wait === "after" ? (job.waiting_after?.tree ?? null) : null,
    working: false,
    decision,
    ladder: null,
  };
}

const PLAIN = {
  branch: null,
  state: "neutral" as StateKey,
  word: "",
  wait: null,
  waitDetail: null,
  working: false,
  decision: null,
  ladder: null,
};

/** Root → orchestrators → leaves. Branches without a node yet hang from their parent branch. */
export function buildTree(job: TreeJob, nodes: NodeTree): TreeNodeModel[] {
  const branches = Object.values(job.manifest.branches);
  const byNode = new Map(branches.filter((b) => b.node_id).map((b) => [b.node_id as string, b]));
  const known = new Set(nodes.nodes.map((n) => n.id));
  const keyOf = (b: JobBranch) => (b.node_id && known.has(b.node_id) ? b.node_id : `branch:${b.name}`);
  const out: TreeNodeModel[] = nodes.nodes.map((node) => {
    const root = node.id === job.root_node_id;
    const branch = byNode.get(node.id);
    const paint = root ? rootNode(job) : branch ? branchNode(job, branch) : PLAIN;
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
      ...branchNode(job, branch),
      key: `branch:${branch.name}`,
      nodeId: branch.node_id ?? null,
      parentKey: parent ? keyOf(parent) : job.root_node_id,
      label: branch.name,
    });
  }
  return out;
}

export interface Placed {
  node: TreeNodeModel;
  col: number;
  row: number;
}

/** A tidy left-to-right layout: column = depth below the root, leaves take successive rows. */
export function layout(nodes: TreeNodeModel[]): Placed[] {
  const keys = new Set(nodes.map((n) => n.key));
  const children = new Map<string | null, TreeNodeModel[]>();
  for (const node of nodes) {
    const parent = node.parentKey !== null && keys.has(node.parentKey) ? node.parentKey : null;
    children.set(parent, [...(children.get(parent) ?? []), node]);
  }
  const placed: Placed[] = [];
  let nextRow = 0;
  const visit = (node: TreeNodeModel, col: number): number => {
    const rows = (children.get(node.key) ?? []).map((child) => visit(child, col + 1));
    const row = rows.length === 0 ? nextRow++ : (rows[0] + rows[rows.length - 1]) / 2;
    placed.push({ node, col, row });
    return row;
  };
  for (const root of children.get(null) ?? []) visit(root, 0);
  return placed;
}

/**
 * The extracted machine that describes branches, or `null`. The skeleton is never hand-drawn: when
 * the extractor has no such machine, nothing is drawn.
 */
export function branchMachine(states: ProjectStates | undefined): StateMachine | null {
  return states?.machines.find((m) => m.states.includes("gating") && m.states.includes("merged")) ?? null;
}
