// §spec diagramas-vivos §7 piece D: the daemon's stale/stuck mark, read out of the snapshot. The shell
// holds no threshold: an item is alarmed only when the daemon put a reason code on it (or on its stage).
import type { OpsSnapshot } from "../common/opsTypes";

/** Items the daemon marked, by `kind:id`, with its reason code. */
export type StaleMarks = ReadonlyMap<string, string>;

export const EMPTY_MARKS: StaleMarks = new Map();

export const markKey = (kind: string, id: string): string => `${kind}:${id}`;

export function staleMarks(snapshot: OpsSnapshot | null): StaleMarks {
  const marks = new Map<string, string>();
  for (const stage of snapshot?.stages ?? []) {
    for (const item of stage.items) {
      // The item's own mark wins over its stage's.
      const reason = item.stale || stage.stale;
      if (reason && !marks.has(markKey(item.kind, item.id))) marks.set(markKey(item.kind, item.id), reason);
    }
  }
  return marks;
}

/** The reason code as words: `gate_running_long` reads "gate running long". */
export const reasonText = (reason: string): string => reason.replace(/[_-]+/g, " ").trim();

export type FixAction = "cancel_request" | "open";

/** What the owner can do about a marked item: a git request is cancelled, anything else opens its controls. */
export function fixFor(kind: string, id: string): FixAction {
  return /^vcs(_request)?$/.test(kind) && /^\d+$/.test(id) ? "cancel_request" : "open";
}
