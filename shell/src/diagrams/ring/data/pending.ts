/** What is running but cannot be placed yet, so that whatever would place it is read at once. */
import { isPostgate, linkage, runPlace, unitKey } from "./linkage";
import type { RawRun, RawTree, RawUnit } from "./raw";
import { plainPath } from "./time";

export interface Pending {
  /** Running tree runs whose node no read tree names; `read` says their tree itself is already read. */
  runs: { runId: string; treeId: string; read: boolean }[];
  /** Worktrees of running checks that no read tree names, the merged-result ones aside. */
  worktrees: Set<string>;
}

export function pending(queue: RawUnit[], runs: RawRun[], trees: Record<string, RawTree>, now: number): Pending {
  const link = linkage(trees);
  const out: Pending = { runs: [], worktrees: new Set() };
  for (const r of runs) {
    const part = r.part_of;
    if (r.status !== "running" || part?.kind !== "tree" || !part.tree_id) continue;
    const node = part.node_id ?? "";
    if (link.nodeOf.has(node) || link.rootOf.has(node)) continue;
    out.runs.push({ runId: String(r.id), treeId: part.tree_id, read: runPlace(r, link, now) !== "unknown" });
  }
  for (const u of queue) {
    if (u.status === "running" && !unitKey(u, link) && !isPostgate(u)) out.worktrees.add(plainPath(u.worktree));
  }
  return out;
}

