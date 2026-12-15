/**
 * The blocking graph of what waits on the owner (diagramas-vivos spec §2 D3): pure data, no React.
 * Each waiting item is followed by what it blocks; more blocked things sort it higher.
 */

export type WaitingFamily = "asks" | "proposals" | "runs_awaiting_approval" | "tree_decisions" | "vcs_owner_merges";

/** One row of `GET /waiting/blocking`. */
export interface WaitingItem {
  family: WaitingFamily;
  id: string;
  title: string;
  blocks: "chat" | "run" | "branch" | "tree" | "merge" | "nothing";
  since: string;
  project_id: string | null;
  chat_id: string | null;
  run_id: number | null;
  tree_id: string | null;
  node_id: string | null;
  decision_ids: string[];
}

export interface MachineAnswer {
  family: "asks" | "tree_decisions";
  id: string;
  answered_by: "judge" | "selector" | "auto_default" | "auto_resolve" | "resolver";
  answer: string | null;
  title: string;
  at: string;
}

export interface BlockingResponse {
  items: WaitingItem[];
  machine_answers: MachineAnswer[];
}

/** The slice of `GET /trees/overview` used to name trees and branches. */
export interface OverviewTree {
  id: string;
  title: string;
  state: string;
  waiting: { decision_id: string; node_id: string; branch: string | null }[];
}

/** Tree `tree` does not start until tree `after` is over. */
export interface AfterLink {
  tree: string;
  after: string;
}

export interface Blocked {
  id: string;
  kind: "chat" | "run" | "branch" | "tree" | "merge" | "after";
  label: string;
  tip: string;
  /** Column: 1 is what the item holds directly, 2 and on are trees queued behind it. */
  depth: number;
  /** `null` hangs off the waiting item itself. */
  parent: string | null;
}

export interface BlockingRow {
  key: string;
  item: WaitingItem;
  blocked: Blocked[];
}

export const rowKey = (item: WaitingItem): string => `${item.family}:${item.id}`;

/**
 * A land-owner merge shows up twice, as the vcs request and as the tree decision. The daemon
 * already folds them; this keeps the graph at one item if both ever arrive.
 */
export function dedupeMerges(items: WaitingItem[]): WaitingItem[] {
  const merges = items.filter((i) => i.family === "vcs_owner_merges");
  const twinOf = (i: WaitingItem) =>
    i.family === "tree_decisions" ? merges.find((m) => i.id.startsWith(`land-owner-${m.id}-`)) : undefined;
  return items.flatMap((item) => {
    if (twinOf(item)) return [];
    if (item.family !== "vcs_owner_merges") return [item];
    const twins = items.filter((i) => twinOf(i) === item);
    if (twins.length === 0) return [item];
    return [
      {
        ...item,
        tree_id: item.tree_id ?? twins[0]?.tree_id ?? null,
        decision_ids: [...new Set([...item.decision_ids, ...twins.map((t) => t.id)])],
      },
    ];
  });
}

function treeOf(item: WaitingItem, trees: OverviewTree[]): OverviewTree | string | null {
  if (item.tree_id !== null) return trees.find((t) => t.id === item.tree_id) ?? item.tree_id;
  return trees.find((t) => t.waiting.some((w) => item.decision_ids.includes(w.decision_id))) ?? null;
}

function direct(item: WaitingItem, tree: OverviewTree | string | null): Omit<Blocked, "depth" | "parent"> | null {
  const id = `${rowKey(item)}>direct`;
  const treeName = tree === null ? null : typeof tree === "string" ? tree : tree.title;
  switch (item.blocks) {
    case "chat":
      return { id, kind: "chat", label: "chat stopped", tip: item.chat_id ?? item.title };
    case "run":
      return {
        id,
        kind: "run",
        label: item.run_id === null ? "run · slot held" : `run #${item.run_id} · slot held`,
        tip: "Holds its concurrency slot until you answer.",
      };
    case "branch": {
      const wait = typeof tree === "object" && tree !== null ? tree.waiting.find((w) => w.node_id === item.node_id) : undefined;
      const branch = wait?.branch ?? item.node_id;
      return { id, kind: "branch", label: "branch parked", tip: [branch, treeName].filter(Boolean).join(" · ") };
    }
    case "tree":
      return { id, kind: "tree", label: "tree waiting", tip: treeName ?? item.title };
    case "merge":
      return { id, kind: "merge", label: "merge waiting", tip: [item.title, treeName].filter(Boolean).join(" · ") };
    case "nothing":
      return null;
  }
}

export function buildRows(items: WaitingItem[], trees: OverviewTree[], after: AfterLink[]): BlockingRow[] {
  const rows = dedupeMerges(items).map((item): BlockingRow => {
    const key = rowKey(item);
    const tree = treeOf(item, trees);
    const first = direct(item, tree);
    const blocked: Blocked[] = first === null ? [] : [{ ...first, depth: 1, parent: null }];
    const treeId = tree === null || typeof tree === "string" ? tree : tree.id;

    // Trees queued behind this one, and behind those. `seen` stops a cycle.
    const seen = new Set<string>(treeId === null ? [] : [treeId]);
    const queue = treeId === null ? [] : [{ tree: treeId, parent: first?.id ?? null, depth: first ? 1 : 0 }];
    for (let next = queue.shift(); next !== undefined; next = queue.shift()) {
      for (const link of after) {
        if (link.after !== next.tree || seen.has(link.tree)) continue;
        seen.add(link.tree);
        const title = trees.find((t) => t.id === link.tree)?.title ?? link.tree;
        const id = `${key}>after:${link.tree}`;
        blocked.push({ id, kind: "after", label: title, tip: "Starts after this tree is over.", depth: next.depth + 1, parent: next.parent });
        queue.push({ tree: link.tree, parent: id, depth: next.depth + 1 });
      }
    }
    return { key, item, blocked };
  });
  // Most unblocked first; among equals, the one waiting longest.
  return rows.sort((a, b) => b.blocked.length - a.blocked.length || a.item.since.localeCompare(b.item.since));
}

export interface Placed {
  id: string;
  /** Column (order) and lane (parallel), in grid units. */
  col: number;
  lane: number;
}

/** Lanes: one per leaf of each row's chain, rows one under another. */
export function place(rows: BlockingRow[]): { nodes: Placed[]; lanes: number; cols: number } {
  const nodes: Placed[] = [];
  let lane = 0;
  let cols = 1;
  for (const row of rows) {
    const walk = (parent: string | null) => {
      for (const child of row.blocked.filter((b) => b.parent === parent)) {
        cols = Math.max(cols, child.depth + 1);
        const mine = lane;
        nodes.push({ id: child.id, col: child.depth, lane: mine });
        const before = lane;
        walk(child.id);
        if (lane === before) lane += 1;
      }
    };
    nodes.push({ id: row.key, col: 0, lane });
    const before = lane;
    walk(null);
    if (lane === before) lane += 1;
  }
  return { nodes, lanes: lane, cols };
}
