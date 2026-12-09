// §spec editor-visual-de-workflows
import type { RawEdge, RawGraph, RawNode } from "../data/workflow-editor";
import type { GraphEdge, GraphNode } from "../data/workflow-graph";

/**
 * The editor's working copy: the raw graph, the body files it references, and the renames made
 * since the last save. Pure functions only; every one returns a new draft and never mutates.
 */
export interface Draft {
  graph: RawGraph;
  bodies: Record<string, string>;
  /** old id -> current id, chains collapsed. */
  renames: Record<string, string>;
}

export interface History {
  past: Draft[];
  present: Draft;
  future: Draft[];
  saved: Draft;
  /** The coalesce key of the last commit; undo, redo, save and a keyless commit clear it. */
  lastKey?: string;
}

export type NodeKindRaw = RawNode["type"];

export function startHistory(draft: Draft): History {
  return { past: [], present: draft, future: [], saved: draft };
}

/** The history without a coalesce key: the next keyed commit starts a new undo step. */
function unkeyed(h: History): History {
  const out = { ...h };
  delete out.lastKey;
  return out;
}

/**
 * Records `next` as one undo step. Consecutive commits with the same `key` (typing in one field:
 * `node:<id>:<field>`, `edge:<i>:<field>`, `body:<path>`) replace the present entry instead of
 * pushing a new one, so a run of keystrokes undoes as a whole. A keyless commit, undo, redo or
 * save ends the run.
 */
export function commit(h: History, next: Draft, key?: string): History {
  if (next === h.present) return h;
  const base = unkeyed(h);
  const coalesce = key !== undefined && key === h.lastKey && h.past.length > 0;
  const out: History = coalesce
    ? { ...base, present: next, future: [] }
    : { ...base, past: [...h.past, h.present], present: next, future: [] };
  if (key !== undefined) out.lastKey = key;
  return out;
}

export function undo(h: History): History {
  const previous = h.past[h.past.length - 1];
  if (previous === undefined) return h;
  return { ...unkeyed(h), past: h.past.slice(0, -1), present: previous, future: [h.present, ...h.future] };
}

export function redo(h: History): History {
  const next = h.future[0];
  if (next === undefined) return h;
  return { ...unkeyed(h), past: [...h.past, h.present], present: next, future: h.future.slice(1) };
}

export function isDirty(h: History): boolean {
  return JSON.stringify(h.present) !== JSON.stringify(h.saved);
}

/** The present draft becomes the saved one; renames restart from empty. */
export function markSaved(h: History): History {
  const saved: Draft = { ...h.present, renames: {} };
  return { ...unkeyed(h), present: saved, saved };
}

function withGraph(d: Draft, nodes: RawNode[], edges: RawEdge[]): Draft {
  return { ...d, graph: { ...d.graph, nodes, edges } };
}

export function addNode(d: Draft, kind: NodeKindRaw, after?: string): { draft: Draft; id: string } {
  const taken = new Set(d.graph.nodes.map((n) => n.id));
  let n = 1;
  while (taken.has(`${kind}-${n}`)) n += 1;
  const id = `${kind}-${n}`;
  const node: RawNode = { id, type: kind };
  let bodies = d.bodies;
  if (kind === "agent") {
    const path = `nodes/${id}.md`;
    node.body = path;
    bodies = { ...bodies, [path]: "" };
  }
  const edges =
    after !== undefined && taken.has(after) ? [...d.graph.edges, { from: after, to: id }] : d.graph.edges;
  return { draft: { ...withGraph(d, [...d.graph.nodes, node], edges), bodies }, id };
}

export function removeNodes(d: Draft, ids: string[]): Draft {
  if (ids.length === 0) return d;
  const gone = new Set(ids);
  const nodes = d.graph.nodes
    .filter((n) => !gone.has(n.id))
    .map((n) => {
      const next: RawNode = { ...n };
      if (next.each !== undefined) {
        const each = next.each.filter((e) => !gone.has(e));
        if (each.length === 0) delete next.each;
        else next.each = each;
      }
      if (next.source !== undefined && gone.has(next.source)) delete next.source;
      return next;
    });
  const edges = d.graph.edges.filter((e) => !gone.has(e.from) && !gone.has(e.to));
  return withGraph(d, nodes, edges);
}

export function removeEdges(d: Draft, indexes: number[]): Draft {
  if (indexes.length === 0) return d;
  const gone = new Set(indexes);
  return withGraph(
    d,
    d.graph.nodes,
    d.graph.edges.filter((_, i) => !gone.has(i)),
  );
}

export function connect(d: Draft, from: string, to: string): Draft {
  if (from === to) return d;
  const known = new Set(d.graph.nodes.map((n) => n.id));
  if (!known.has(from) || !known.has(to)) return d;
  if (d.graph.edges.some((e) => e.from === from && e.to === to)) return d;
  return withGraph(d, d.graph.nodes, [...d.graph.edges, { from, to }]);
}

export type NodePatch = Partial<Record<Exclude<keyof RawNode, "id">, string | number | string[] | undefined>>;

/** An empty string, an empty list or `undefined` removes the key. */
export function patchNode(d: Draft, id: string, patch: NodePatch): Draft {
  const nodes = d.graph.nodes.map((n) => {
    if (n.id !== id) return n;
    const next: Record<string, unknown> = { ...n };
    for (const [key, value] of Object.entries(patch)) {
      if (value === undefined || value === "" || (Array.isArray(value) && value.length === 0)) delete next[key];
      else next[key] = value;
    }
    return next as unknown as RawNode;
  });
  return withGraph(d, nodes, d.graph.edges);
}

/** Setting `when` removes `verdict` and the other way round; `undefined` clears that key. */
export function patchEdge(d: Draft, index: number, patch: { when?: string; verdict?: "pass" | "fail" }): Draft {
  const edges = d.graph.edges.map((e, i) => {
    if (i !== index) return e;
    const next: RawEdge = { from: e.from, to: e.to };
    // A patch replaces the pair as a whole; `when` wins if (wrongly) both come set.
    const touched = "when" in patch || "verdict" in patch;
    const when = touched ? patch.when : e.when;
    const verdict = touched ? patch.verdict : e.verdict;
    if (when !== undefined && when !== "") next.when = when;
    else if (verdict !== undefined) next.verdict = verdict;
    return next;
  });
  return withGraph(d, d.graph.nodes, edges);
}

export function renameNode(d: Draft, oldId: string, nextRaw: string): { draft: Draft } | { error: string } {
  const next = nextRaw.trim();
  if (next === "") return { error: "A name is required" };
  if (/\s/.test(next)) return { error: "No spaces in a name" };
  if (next === oldId) return { draft: d };
  if (d.graph.nodes.some((n) => n.id === next)) return { error: "That name is taken" };
  const swap = (id: string) => (id === oldId ? next : id);
  const nodes = d.graph.nodes.map((n) => {
    const out: RawNode = { ...n, id: swap(n.id) };
    if (out.source !== undefined) out.source = swap(out.source);
    if (out.each !== undefined) out.each = out.each.map(swap);
    return out;
  });
  const edges = d.graph.edges.map((e) => ({ ...e, from: swap(e.from), to: swap(e.to) })).filter((e) => e.from !== e.to);
  // Collapse chains: whatever pointed at the old id now points at the new one.
  const renames: Record<string, string> = {};
  let chained = false;
  for (const [from, to] of Object.entries(d.renames)) {
    if (to === oldId) chained = true;
    renames[from] = to === oldId ? next : to;
  }
  if (!chained) renames[oldId] = next;
  for (const [from, to] of Object.entries(renames)) if (from === to) delete renames[from];
  return { draft: { ...withGraph(d, nodes, edges), renames } };
}

export function setBody(d: Draft, path: string, text: string): Draft {
  return { ...d, bodies: { ...d.bodies, [path]: text } };
}

/** Only bodies still referenced by a node, and new or different from what was loaded. */
export function changedBodies(d: Draft, loaded: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const n of d.graph.nodes) {
    if (n.body === undefined) continue;
    const text = d.bodies[n.body];
    if (text === undefined) continue;
    if (loaded[n.body] !== text) out[n.body] = text;
  }
  return out;
}

export function toView(graph: RawGraph): GraphNode[] {
  const gates = new Set(graph.edges.filter((e) => e.verdict !== undefined).map((e) => e.from));
  return graph.nodes.map((n) => ({
    id: n.id,
    type: n.type,
    role: gates.has(n.id) ? "gate" : "plain",
    label: n.label ?? n.id,
    disabled: false,
    overridden: false,
    fields: [],
  }));
}

export function toViewEdges(graph: RawGraph): GraphEdge[] {
  return graph.edges.map((e) => ({
    from: e.from,
    to: e.to,
    ...(e.when === undefined ? {} : { when: e.when }),
    ...(e.verdict === undefined ? {} : { verdict: e.verdict }),
  }));
}
