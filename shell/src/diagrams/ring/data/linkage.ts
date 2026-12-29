/** Which tree and branch a ticket, a worktree, a work node or a run belongs to. */
import type { RawRun, RawTree, RawUnit } from "./raw";
import { plainPath, ts } from "./time";

/** `[tree id, branch key]`; the branch is `null` when only the tree is known. */
export type BranchRef = [string, string | null];

export interface Linkage {
  ticketOf: Map<number | string, BranchRef>;
  worktreeOf: Map<string, BranchRef>;
  nodeOf: Map<string, BranchRef>;
  rootOf: Map<string, string>;
  trees: Record<string, RawTree>;
}

export function linkage(trees: Record<string, RawTree>): Linkage {
  const ticketOf = new Map<number | string, BranchRef>();
  const nodeOf = new Map<string, BranchRef>();
  const rootOf = new Map<string, string>();
  const shared = new Map<string, BranchRef[]>();
  for (const [tid, tree] of Object.entries(trees)) {
    if (tree.root_node_id) rootOf.set(tree.root_node_id, tid);
    for (const [n, b] of Object.entries(tree.manifest.branches)) {
      for (const t of [b.gate_ticket, b.gate_check_ticket, b.gate_recheck_ticket]) if (t) ticketOf.set(t.ticket, [tid, n]);
      if (b.node_id) nodeOf.set(b.node_id, [tid, n]);
      if (b.worktree) {
        const at = plainPath(b.worktree);
        shared.set(at, [...(shared.get(at) ?? []), [tid, n]]);
      }
    }
  }
  // A worktree two branches name is nobody's.
  const worktreeOf = new Map([...shared].filter(([, v]) => v.length === 1).map(([k, v]) => [k, v[0]]));
  return { ticketOf, worktreeOf, nodeOf, rootOf, trees };
}

export function unitKey(u: RawUnit, link: Linkage): BranchRef | null {
  const byTicket = u.origin === "verify" && u.origin_id != null ? link.ticketOf.get(u.origin_id) : undefined;
  return byTicket ?? link.worktreeOf.get(plainPath(u.worktree)) ?? null;
}

/** A check of the merged result, the one kind of unlinked check known to be on master. */
export function isPostgate(u: RawUnit): boolean {
  return (plainPath(u.worktree).split("/").pop() ?? "").startsWith("postgate");
}

/** A part_of-less run younger than this is not yet known to be outside every tree. */
export const LOOSE_AFTER = 15;

export function runSince(r: RawRun): number | null {
  return ts(r.lineage?.find((x) => String(x.id) === String(r.id))?.started_at);
}

/**
 * Where a running agent works: a branch, a tree, `"loose"` (no tree) or `"unknown"` (its tree is
 * not read yet, or it is too young to tell). Unknown is never shown as anywhere.
 */
export function runPlace(r: RawRun, link: Linkage, now: number): BranchRef | "loose" | "unknown" {
  const part = r.part_of;
  if (part?.kind === "tree") {
    const node = part.node_id ?? "";
    const known = link.nodeOf.get(node);
    if (known) return known;
    const root = link.rootOf.get(node);
    if (root) return [root, null];
    // A node not listed yet, of a tree that is read: it counts on that tree's main line.
    const tid = part.tree_id;
    if (!tid || !Object.prototype.hasOwnProperty.call(link.trees, tid)) return "unknown";
    return link.nodeOf.get(link.trees[tid].root_node_id ?? "") ?? [tid, null];
  }
  const since = runSince(r);
  return !part && since !== null && now - since < LOOSE_AFTER ? "unknown" : "loose";
}
