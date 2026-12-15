import type { StateKey } from "../common/encoding";
import type { ManifestBranch, TreeDetail, WorkNode } from "./data";

/** The stem branch the root node works in (`tree_job/root.rs`). */
export const ROOT_BRANCH = "root";
export const FEATURE_ID = "feature";
export const TARGET_ID = "target";
export const branchId = (name: string) => `branch:${name}`;

export type WaitKind =
  | "decision"
  | "waits_for"
  | "after"
  | "pending_start"
  | "merge_queue"
  | "final_verification";

export const WAIT_LABEL: Record<WaitKind, string> = {
  decision: "Needs your decision",
  waits_for: "Waits for a sibling",
  after: "Waits for another tree",
  pending_start: "Pending start",
  merge_queue: "In the merge queue",
  final_verification: "Final verification",
};

export interface Wait {
  kind: WaitKind;
  detail: string | null;
}

export interface Question {
  decisionId: string;
  text: string;
}

export interface Ladder {
  text: string;
  /** Known only once the daemon says how many fixes ran; drives the ticks. */
  ticks: number | null;
}

export type Role = "root" | "orchestrator" | "leaf" | "feature" | "target";

export interface DiagramNode {
  id: string;
  name: string;
  role: Role;
  /** The branch state as the daemon spells it; `null` when there is none yet. */
  state: string | null;
  /** The single state word under the node. */
  word: string;
  hue: StateKey;
  /** Not real yet: dashed. */
  future: boolean;
  waits: Wait[];
  ladder: Ladder | null;
  question: Question | null;
  x: number;
  y: number;
}

export interface DiagramLink {
  id: string;
  from: string;
  to: string;
  future: boolean;
  blocked: boolean;
}

export interface Diagram {
  nodes: DiagramNode[];
  links: DiagramLink[];
  width: number;
  height: number;
}

export const NODE_W = 96;
export const NODE_H = 72;
const ROW = 84;
const MIN_GAP = 40;
const MAX_GAP = 300;

const RUNNING = new Set(["open", "building", "gating", "fixing", "reviewing"]);
const DONE = new Set(["green", "merged", "done"]);
const RESCUED = /after (\d+) automatic fixes and a rescue run/i;

/** The paint of a branch, from the BRANCH state (never the node's). */
export function branchHue(state: string | null, asksOwner: boolean): StateKey {
  if (state === "dropped") return "cancelled";
  if (asksOwner) return "waiting";
  if (state === "red") return "red";
  if (state !== null && DONE.has(state)) return "done";
  if (state !== null && RUNNING.has(state)) return "running";
  return "neutral";
}

/** `attempt k/N → next step`. `k` is `?` while the daemon does not report it: never guessed. */
export function ladderFor(state: string | null, question: string | null): Ladder | null {
  const rescued = question === null ? null : RESCUED.exec(question);
  if (rescued !== null) {
    const n = Number(rescued[1]);
    return { text: `attempt ${n}/${n} and the rescue → your answer`, ticks: n + 1 };
  }
  if (state === "fixing") return { text: "attempt ?/4 → gate again", ticks: null };
  if (state === "red") return { text: "attempt ?/4 → fix run or rescue", ticks: null };
  return null;
}

/** The nearest work-node ancestor that owns a branch; the manifest's own `parent` otherwise. */
function parentName(
  branch: ManifestBranch,
  branches: Record<string, ManifestBranch>,
  work: Map<string, WorkNode>,
  owners: Map<string, string>,
): string | null {
  if (branch.name === ROOT_BRANCH) return null;
  const seen = new Set<string>();
  let id = branch.node_id ? (work.get(branch.node_id)?.parent_id ?? null) : null;
  while (id !== null && !seen.has(id)) {
    seen.add(id);
    const owner = owners.get(id);
    if (owner !== undefined && owner !== branch.name) return owner;
    id = work.get(id)?.parent_id ?? null;
  }
  if (branch.parent && branch.parent !== branch.name && branches[branch.parent]) return branch.parent;
  return branches[ROOT_BRANCH] ? ROOT_BRANCH : null;
}

function treeHue(state: string, waitingAfter: boolean): StateKey {
  if (state === "done") return "done";
  if (state === "failed") return "red";
  if (state === "abandoned" || state === "cancelled") return "cancelled";
  if (state === "waiting") return "waiting";
  return waitingAfter ? "neutral" : "running";
}

export function buildDiagram(detail: TreeDetail, workNodes: WorkNode[]): Diagram {
  const { manifest } = detail;
  const branches = manifest.branches ?? {};
  const work = new Map(workNodes.map((node) => [node.id, node]));
  const owners = new Map<string, string>();
  for (const branch of Object.values(branches)) {
    if (branch.node_id) owners.set(branch.node_id, branch.name);
  }
  const hasRoot = Boolean(branches[ROOT_BRANCH]);
  const stem = hasRoot ? branchId(ROOT_BRANCH) : FEATURE_ID;
  const decisions = detail.open_decisions ?? [];
  const pending = new Map((detail.pending_starts ?? []).map((entry) => [entry.name, entry]));
  const after = detail.waiting_after ?? null;
  const afterWait: Wait | null =
    after === null ? null : { kind: "after", detail: after.reason ?? after.tree };

  const nodes = new Map<string, DiagramNode>();
  const parents = new Map<string, string>();
  const add = (node: Omit<DiagramNode, "x" | "y">, parent: string | null) => {
    nodes.set(node.id, { ...node, x: 0, y: 0 });
    if (parent !== null) parents.set(node.id, parent);
  };

  for (const branch of Object.values(branches)) {
    const park = branch.park ?? null;
    const sibling = park?.waits_for ?? null;
    const open = decisions.find((entry) => entry.branch === branch.name);
    let question: Question | null = null;
    if (sibling === null) {
      const decisionId = open?.id ?? park?.decision_id ?? null;
      const text = open?.question ?? park?.question ?? null;
      if (decisionId !== null && (branch.state === "parked" || open !== undefined)) {
        question = { decisionId, text: text ?? "" };
      }
    }
    const waits: Wait[] = [];
    if (question !== null) waits.push({ kind: "decision", detail: null });
    if (sibling !== null) waits.push({ kind: "waits_for", detail: sibling });
    if (afterWait !== null && (branch.name === ROOT_BRANCH || branch.state === "queued")) {
      waits.push(afterWait);
    }
    const start = pending.get(branch.name);
    if (start !== undefined) waits.push({ kind: "pending_start", detail: start.reason ?? null });
    if (branch.merge_request_id && branch.state !== "merged" && branch.state !== "dropped") {
      waits.push({ kind: "merge_queue", detail: null });
    }

    const parent = parentName(branch, branches, work, owners);
    const kind = branch.node_id ? work.get(branch.node_id)?.kind : undefined;
    add(
      {
        id: branchId(branch.name),
        name: branch.name,
        role: branch.name === ROOT_BRANCH ? "root" : kind === "orchestrator" ? "orchestrator" : "leaf",
        state: branch.state,
        word: branch.state,
        hue: branchHue(branch.state, question !== null),
        future: branch.state === "queued",
        waits,
        ladder: ladderFor(branch.state, question?.text ?? park?.question ?? null),
        question,
      },
      parent === null ? FEATURE_ID : branchId(parent),
    );
  }

  for (const [name, start] of pending) {
    if (branches[name]) continue;
    add(
      {
        id: branchId(name),
        name,
        role: "leaf",
        state: null,
        word: "pending",
        hue: "neutral",
        future: true,
        waits: [{ kind: "pending_start", detail: start.reason ?? null }],
        ladder: null,
        question: null,
      },
      stem,
    );
  }

  const finalState = manifest.final_fix?.state ?? null;
  const featureWaits: Wait[] = [];
  if (finalState === "requested" || finalState === "running" || finalState === "parked") {
    featureWaits.push({ kind: "final_verification", detail: finalState });
  }
  if (!hasRoot && afterWait !== null) featureWaits.push(afterWait);
  add(
    {
      id: FEATURE_ID,
      name: detail.feature_branch ?? "feature branch",
      role: "feature",
      state: detail.state,
      word: detail.state,
      hue: treeHue(detail.state, after !== null),
      future: false,
      waits: featureWaits,
      ladder: null,
      question: null,
    },
    TARGET_ID,
  );

  const landing = manifest.landing ?? null;
  add(
    {
      id: TARGET_ID,
      name: landing === "held" ? "held" : "master",
      role: "target",
      state: landing,
      word: landing === "integration" ? "landed" : landing === null ? "pending" : landing,
      hue: landing === "integration" ? "done" : "neutral",
      future: landing === null,
      waits: [],
      ladder: null,
      question: null,
    },
    null,
  );

  // A decision of the tree itself has no branch: it belongs to the root.
  const treeDecision = decisions.find((entry) => !entry.branch || (!hasRoot && entry.branch === ROOT_BRANCH));
  const stemNode = nodes.get(stem);
  if (treeDecision !== undefined && stemNode !== undefined && stemNode.question === null) {
    stemNode.question = { decisionId: treeDecision.id, text: treeDecision.question ?? "" };
    stemNode.waits = [{ kind: "decision", detail: null }, ...stemNode.waits];
    stemNode.hue = "waiting";
  }

  // A manifest that names a parent loop still has to be drawn: cut it at the feature branch.
  for (const id of parents.keys()) {
    const seen = new Set([id]);
    let at = parents.get(id);
    while (at !== undefined && at !== TARGET_ID) {
      if (seen.has(at)) {
        parents.set(id, FEATURE_ID);
        break;
      }
      seen.add(at);
      at = parents.get(at);
    }
  }

  const links: DiagramLink[] = [];
  for (const [from, to] of parents) {
    const node = nodes.get(from)!;
    if (node.state === "dropped") continue;
    if (node.role === "feature") {
      links.push({
        id: `${from}>${to}`,
        from,
        to,
        future: landing !== "integration",
        blocked: Boolean(manifest.land_failure),
      });
      continue;
    }
    const branch = branches[node.name];
    links.push({
      id: `${from}>${to}`,
      from,
      to,
      future: node.state !== "merged" && node.state !== "done",
      blocked: node.state === "red" || Boolean(branch?.conflict_request_id && node.state !== "merged"),
    });
  }

  return { ...layout(nodes, parents), links };
}

/**
 * Merges flow left to right: the deepest branches on the left, `master` last. Leaves take
 * consecutive rows and a parent sits between its children. A column gap grows with the tallest
 * rise it has to carry, so links stay horizontal plus 45° wherever the cap allows.
 */
function layout(nodes: Map<string, DiagramNode>, parents: Map<string, string>) {
  const children = new Map<string, string[]>();
  for (const [child, parent] of parents) {
    children.set(parent, [...(children.get(parent) ?? []), child]);
  }
  const depth = new Map<string, number>();
  let row = 0;
  const place = (id: string, level: number): number => {
    depth.set(id, level);
    const kids = children.get(id) ?? [];
    let y: number;
    if (kids.length === 0) {
      y = row * ROW;
      row += 1;
    } else {
      const ys = kids.map((kid) => place(kid, level + 1));
      y = (ys[0] + ys[ys.length - 1]) / 2;
    }
    nodes.get(id)!.y = y;
    return y;
  };
  place(TARGET_ID, 0);

  const deepest = Math.max(...depth.values());
  const columns = new Array<number>(deepest + 1).fill(0);
  for (let level = deepest - 1; level >= 0; level -= 1) {
    let rise = 0;
    for (const [child, parent] of parents) {
      if (depth.get(parent) === level) rise = Math.max(rise, Math.abs(nodes.get(child)!.y - nodes.get(parent)!.y));
    }
    columns[level] = columns[level + 1] + NODE_W + Math.min(MAX_GAP, Math.max(MIN_GAP, rise - NODE_W / 2));
  }
  for (const node of nodes.values()) node.x = columns[depth.get(node.id) ?? 0];

  return { nodes: [...nodes.values()], width: columns[0] + NODE_W, height: Math.max(1, row) * ROW };
}
