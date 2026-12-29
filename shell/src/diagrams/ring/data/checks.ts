/** The checks read so far, by worktree, and which worktrees' own history is still to come. */
import type { RawHistory, RawTree, RawUnit } from "./raw";
import { plainPath } from "./time";

export const running = (list: RawUnit[]) => new Map(list.filter((u) => u.status === "running").map((u) => [u.unit, u]));

/** The units that started or ended between two answers of the queue. */
export const movedUnits = (before: ReadonlyMap<RawUnit["unit"], RawUnit>, after: ReadonlyMap<RawUnit["unit"], RawUnit>) =>
  [...before.keys()].filter((k) => !after.has(k)).concat([...after.keys()].filter((k) => !before.has(k)));

export interface RunsSoFar {
  /** The run listing has answered. */
  read: boolean;
  ids: readonly string[];
  detailed: ReadonlyMap<string, unknown>;
  treeOf: ReadonlyMap<string, string>;
}

/** Trees whose records are not all in: how long ago anything of theirs happened cannot be said yet. */
export function partialTrees(trees: ReadonlyMap<string, RawTree>, checks: CheckStore, runs: RunsSoFar): Set<string> {
  const unplaced = new Set(runs.ids.filter((id) => !runs.detailed.has(id)).map((id) => runs.treeOf.get(id)));
  return new Set([...trees].filter(([id, tree]) => !runs.read || unplaced.has(id) || !checks.covers(tree)).map(([id]) => id));
}

export class CheckStore {
  private history = new Map<string, Map<RawUnit["unit"], RawUnit>>();
  /** Worktrees to read on their own, as the daemon wrote them. */
  private wanted = new Set<string>();
  /** Worktrees (plain paths) whose own history has been asked for, and those that answered. */
  private asked = new Set<string>();
  private complete = new Set<string>();

  want(worktree: string) {
    this.wanted.add(worktree);
  }

  /** Once per worktree of a tree, even when the latest-of-all read holds some of it: that one reaches back hours only. */
  wantOnce(worktree: string) {
    const at = plainPath(worktree);
    if (this.asked.has(at)) return;
    this.asked.add(at);
    this.wanted.add(worktree);
  }

  /** The worktree to read next: one with a check in the queue before the others. */
  next(queue: readonly RawUnit[] | null = null): string | undefined {
    const live = new Set(queue?.map((u) => u.worktree && plainPath(u.worktree)));
    for (const worktree of this.wanted) if (live.has(plainPath(worktree))) return worktree;
    return this.wanted.values().next().value;
  }

  sent(worktree: string) {
    this.wanted.delete(worktree);
  }

  /** An answer: of one worktree, or with null of the latest of all. */
  take(worktree: string | null, units: RawUnit[]) {
    for (const u of units) {
      if (!u.worktree) continue;
      const at = plainPath(u.worktree);
      if (!this.history.has(at)) this.history.set(at, new Map());
      this.history.get(at)!.set(u.unit, u);
    }
    if (worktree) this.complete.add(plainPath(worktree));
  }

  /** Whether every worktree of the tree has answered for itself. */
  covers(tree: RawTree): boolean {
    return Object.values(tree.manifest.branches).every((b) => !b.worktree || this.complete.has(plainPath(b.worktree)));
  }

  /** Keeps only what `named` (plain paths) lists. */
  keep(named: ReadonlySet<string>) {
    for (const map of [this.history, this.asked, this.complete]) for (const at of map.keys()) if (!named.has(at)) map.delete(at);
  }

  /** The checks to draw: a unit last seen running and now absent from the queue has no known end. */
  drawn(live: ReadonlySet<RawUnit["unit"]>): RawHistory {
    const out: RawHistory = {};
    for (const [at, units] of this.history) out[at] = [...units.values()].filter((u) => u.finished_at || live.has(u.unit));
    return out;
  }
}
