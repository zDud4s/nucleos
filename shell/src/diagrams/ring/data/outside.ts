/** Checks of worktrees no open tree names, and when that is certain enough to show them outside every tree. */
import { URGENT } from "./contract";
import { running } from "./checks";
import type { RawUnit } from "./raw";
import { plainPath, ts } from "./time";

export class Outside {
  private unlinked = new Map<string, number>();
  /** Worktrees (plain paths) confirmed to belong to no tree. */
  readonly confirmed = new Set<string>();

  /** A check already running at the first answer dates from its start: a journal read begun since counts. */
  seed(units: RawUnit[], now: number) {
    for (const u of running(units).values())
      if (u.worktree) this.unlinked.set(plainPath(u.worktree), Math.min(now, ts(u.started_at) ?? now));
  }

  /** `worktrees` are those no tree read so far names; `missing`, that one is still to be read. */
  settle(worktrees: ReadonlySet<string>, now: number, journalFrom: number, missing: boolean) {
    for (const at of this.unlinked.keys()) {
      if (worktrees.has(at)) continue;
      this.unlinked.delete(at);
      this.confirmed.delete(at);
    }
    let changed = false;
    let stale = false;
    for (const at of worktrees) {
      const seen = this.unlinked.get(at) ?? now;
      this.unlinked.set(at, seen);
      if (this.confirmed.has(at)) continue;
      // Outside every tree once a journal read begun after it appeared still does not name it.
      if (journalFrom > seen && now - seen >= URGENT && !missing) {
        this.confirmed.add(at);
        changed = true;
      } else if (journalFrom <= seen) stale = true;
    }
    return { changed, stale };
  }
}
