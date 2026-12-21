// The tree layers of the room: the Build scene (one circle per tree, a dependent one beside what it waits
// after) and the live tree as the metro's input. Pure; the prototype's `sceneStage("build")` and `adapt`.
import type { Tree } from "../../data/trees";
import type { JobBranch, TreeJob } from "../tree/data";
import { deadlineOf, type TreeNodeModel } from "../tree/model";
import { formatAge } from "../journey/model";
import type { LaneWait, MetroHist, MetroNode, MetroTree } from "./metro";
import { M, X, Y, trunc, type SNode, type Scene, type SEdge, type Tone } from "./types";
import type { ExKid } from "./Room";

/** The root node's id in the metro tree (the prototype's `root`). */
export const ROOT_ID = "root";

/** A branch's history in the prototype's words: gating then red, one `fixing` per attempt, the state it is in. */
function histOf(n: TreeNodeModel, now: number): MetroHist[] {
  const start = n.startAt ?? n.progressAt ?? now - 5 * M;
  const out: MetroHist[] = [["open", start]];
  let at = start;
  const push = (state: string, t: number, note?: string) => {
    at = Math.max(at, t);
    out.push(note === undefined ? [state, at] : [state, at, note]);
  };
  for (const e of n.events) {
    if (e.label.startsWith("gate")) {
      const tests = e.label.match(/(\d+) tests?/);
      push("gating", e.at - 1000);
      push("red", e.at, tests ? `${tests[1]} tests` : undefined);
    } else push("fixing", e.at);
  }
  const state = n.branch?.state ?? "queued";
  if (state === "merged" || state === "done" || state === "dropped") push(state, n.endAt ?? n.progressAt ?? at);
  else if (state === "fixing" || state === "red") {
    if (n.events.length === 0) push(state, n.progressAt ?? at);
  } else if (state !== "open") push(state, n.progressAt ?? at);
  return out;
}

/** The nearest ancestor with a branch, else the root. */
function laneParent(n: TreeNodeModel, byKey: Map<string, TreeNodeModel>): string {
  let p = n.parentKey === null ? undefined : byKey.get(n.parentKey);
  while (p !== undefined) {
    if (p.branch !== null) return p.branch.name;
    p = p.parentKey === null ? undefined : byKey.get(p.parentKey);
  }
  return ROOT_ID;
}

/** The live tree as the metro's input: the root, one lane per branch, the queued starts as planned lanes. */
export function toMetroTree(job: TreeJob, model: readonly TreeNodeModel[], now: number): MetroTree {
  const byKey = new Map(model.map((n) => [n.key, n]));
  const root = model.find((n) => n.parentKey === null);
  const branches = model.filter((n) => n.branch !== null && n.parentKey !== null);
  const rootStart = root?.startAt ?? Math.min(now, ...branches.map((b) => b.startAt ?? now)) - 2 * M;
  const nodes: MetroNode[] = [
    { id: ROOT_ID, name: job.feature_branch ?? job.id, parent: null, state: root?.word ?? job.state, kind: "root", hist: [["open", rootStart]] },
  ];
  const parents = new Map(branches.map((n) => [(n.branch as JobBranch).name, laneParent(n, byKey)]));
  for (const n of branches) {
    const b = n.branch as JobBranch;
    nodes.push({
      id: b.name,
      name: b.name,
      parent: parents.get(b.name) ?? ROOT_ID,
      state: b.state,
      kind: [...parents.values()].includes(b.name) ? "orch" : "leaf",
      hist: histOf(n, now),
    });
  }
  const known = new Set(nodes.map((n) => n.name));
  const planned = job.pending_starts.filter((p) => !known.has(p.name)).map((p) => ({ id: p.name, name: p.name, parent: ROOT_ID }));
  return { nodes, planned };
}

/** The question a parked branch waits on, as the lane view reads it. */
export function waitOf(n: TreeNodeModel, title: string): LaneWait | null {
  const d = n.decision;
  if (d === null) return null;
  return { fam: "Tree decision", title: d.question || title, since: Date.parse(d.created_at ?? "") || n.progressAt || 0, acts: [] };
}

/** The `after` of a tree: the tree it waits behind. */
export const afterOf = (job: TreeJob | undefined): string | null => job?.waiting_after?.tree ?? null;

/** Open trees only: a finished tree has left Build. */
export const openTrees = (trees: readonly Tree[]): Tree[] => trees.filter((t) => t.state !== "finished" && t.state !== "abandoned");

const nodeOf = (t: Tree, job: TreeJob | undefined, x: number, y: number): SNode => {
  const branches = Object.values(job?.manifest.branches ?? {});
  const total = branches.length + (job?.pending_starts.length ?? 0);
  const merged = branches.filter((b) => b.state === "merged" || b.state === "done").length;
  const held = afterOf(job) !== null;
  const fixing = branches.some((b) => b.state === "fixing" || b.state === "red");
  const parked = t.waiting !== null || branches.some((b) => b.state === "parked");
  const age = t.created_at ? formatAge(Math.max(0, (Date.now() - Date.parse(t.created_at)) / 1000)) : "";
  const hue = parked ? "pending" : held ? "off" : fixing ? "danger" : "active";
  const deadline = deadlineOf(job?.open_decisions[0] ?? null);
  return {
    key: "it-" + t.id,
    x,
    y,
    r: 17,
    hue,
    label: trunc(t.title, 16),
    sub: parked ? "waiting" : held ? "held" : fixing ? "fixing" : "",
    wait: parked,
    prog:
      parked && deadline !== null
        ? { v: Math.max(0, Math.min(1, (deadline - Date.now()) / (2 * 60 * M))), deplete: true }
        : total > 1
          ? { v: merged / total }
          : null,
    busy: hue === "active",
    go: ["build", t.id],
    title: [t.title, `${merged}/${total} merged`, age].filter(Boolean).join(" · "),
    info: [["branches", total], ["merged", merged], ["since", age || "—"]],
  };
};

const branchTone = (state: string): Tone =>
  state === "merged" || state === "done" ? "done" : state === "parked" ? "pending" : state === "fixing" || state === "red" ? "danger" : state === "dropped" ? "off" : "active";

/** The explorer's rows under Build: each open tree with its branches nested by `parent`, `?n` for open decisions. */
export function exTrees(trees: readonly Tree[], jobs: ReadonlyMap<string, TreeJob | undefined>): ExKid[] {
  return openTrees(trees).map((t) => {
    const job = jobs.get(t.id);
    const branches = Object.values(job?.manifest.branches ?? {});
    const names = new Set(branches.map((b) => b.name));
    const waiting = new Set((job?.open_decisions ?? []).map((d) => d.id));
    const row = (b: JobBranch): ExKid => {
      const wait = b.park?.decision_id != null && waiting.has(b.park.decision_id) ? 1 : 0;
      const kids = branches.filter((c) => c.parent === b.name).map(row);
      return {
        id: b.name,
        name: b.name,
        tone: branchTone(b.state),
        go: ["build", t.id, b.name],
        filled: b.state === "merged" || b.state === "done",
        ...(wait ? { wait } : {}),
        ...(kids.length ? { kids } : {}),
      };
    };
    const top = branches.filter((b) => b.parent == null || !names.has(b.parent)).map(row);
    const open = job?.open_decisions.length ?? 0;
    return {
      id: t.id,
      name: t.title,
      tone: nodeOf(t, job, 0, 0).hue as Tone,
      go: ["build", t.id],
      ...(open ? { wait: open } : {}),
      ...(top.length ? { kids: top } : {}),
    };
  });
}

/** The Build scene: a tree that waits after another sits one column to the right, at its y. */
export function sceneBuild(trees: readonly Tree[], jobs: ReadonlyMap<string, TreeJob | undefined>): Scene {
  const open = openTrees(trees);
  const byId = new Map(open.map((t) => [t.id, t]));
  const depth = (t: Tree, seen = new Set<string>()): number => {
    const a = afterOf(jobs.get(t.id));
    const d = a === null ? undefined : byId.get(a);
    return d === undefined || seen.has(d.id) ? 0 : depth(d, new Set([...seen, t.id])) + 1;
  };
  const cols: Tree[][] = [];
  open.forEach((t) => (cols[depth(t)] = cols[depth(t)] ?? []).push(t));
  const nodes: SNode[] = [];
  cols.forEach((c, d) => {
    if (c === undefined) return;
    c.sort((a, b) => a.created_at.localeCompare(b.created_at));
    if (d === 0) {
      c.forEach((t, j) => nodes.push(nodeOf(t, jobs.get(t.id), 0, (j - (c.length - 1) / 2) * Y)));
      return;
    }
    const usedY = new Set<number>();
    c.forEach((t) => {
      const par = nodes.find((n) => n.key === "it-" + afterOf(jobs.get(t.id)));
      let y = par ? par.y : 0;
      while (usedY.has(y)) y += Y;
      usedY.add(y);
      nodes.push(nodeOf(t, jobs.get(t.id), d * X * 1.3, y));
    });
  });
  const edges: SEdge[] = open.flatMap((t) => {
    const a = afterOf(jobs.get(t.id));
    return a !== null && byId.has(a) ? [{ key: "dep-" + t.id, a: "it-" + a, b: "it-" + t.id, cls: "dep" }] : [];
  });
  return { nodes, edges, heads: [], lvl: "stage" };
}
