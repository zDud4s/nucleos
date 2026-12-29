/** What a branch was doing and when. A period is drawn only when a record says so. */
import type { RingSegment, RingSegmentKind } from "../types";
import type { RawJournalBranch, RawUnit } from "./raw";
import { ts } from "./time";

/** `[rank, start, end, kind]`. */
export type Layer = [number, number, number, RingSegmentKind];

const compareLayers = (x: Layer, y: Layer) => x[0] - y[0] || x[1] - y[1] || x[2] - y[2] || (x[3] < y[3] ? -1 : x[3] > y[3] ? 1 : 0);

/** Higher rank wins where periods overlap; touching periods of one kind join. */
export function flatten(layers: Layer[]): RingSegment[] {
  const cuts = [...new Set(layers.flatMap((l) => [l[1], l[2]]))].sort((a, b) => a - b);
  const out: RingSegment[] = [];
  for (let i = 1; i < cuts.length; i++) {
    const a = cuts[i - 1];
    const z = cuts[i];
    let top: Layer | null = null;
    for (const l of layers) if (l[1] <= a && l[2] >= z && (top === null || compareLayers(l, top) > 0)) top = l;
    if (top === null) continue;
    const prev = out[out.length - 1];
    // Under two minutes apart is less than a pixel on the axis.
    if (prev && prev[2] === top[3] && a - prev[1] <= 120) prev[1] = z;
    else out.push([a, z, top[3]]);
  }
  return out;
}

/** Testing, Building, Fixing and Waiting periods of one branch, oldest first. */
export function periods(
  journalBranch: RawJournalBranch | undefined,
  units: Iterable<RawUnit>,
  liveRunSince: number | null,
  now: number,
  /** Not every check is read: what looks like a wait may be one of the missing checks. */
  partial = false,
): RingSegment[] {
  const journal = [...(journalBranch?.journal ?? [])].sort((a, b) => ts(a.at)! - ts(b.at)!);
  const gates = (journalBranch?.gates ?? [])
    .map((g) => [ts(g.at)!, g.verdict] as const)
    .sort((a, b) => a[0] - b[0] || (a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0));
  const tests: [number, number][] = [];
  for (const u of units) {
    const a = ts(u.started_at);
    if (u.status === "skipped_cached") continue; // an earlier result was reused: nothing ran
    if (a === null || a > now) continue;
    let z = ts(u.finished_at);
    if (z === null) {
      if (u.status !== "running") continue;
      z = now;
    }
    tests.push([a, Math.min(z, now)]);
  }
  const opened = new Map<unknown, number>();
  const runs: [number, number][] = [];
  const parks: [number, number][] = [];
  let parked: number | null = null;
  for (const e of journal) {
    const at = ts(e.at)!;
    const id = e.payload?.run_id ?? null;
    if (e.kind === "run_opened") opened.set(id, at);
    else if (e.kind === "run_closed" && opened.has(id)) {
      runs.push([opened.get(id)!, at]);
      opened.delete(id);
    } else if (e.kind === "park" && parked === null) parked = at;
    else if (e.kind === "unpark" && parked !== null) {
      parks.push([parked, at]);
      parked = null;
    }
  }
  if (liveRunSince) runs.push([liveRunSince, now]);

  const redBefore = (t: number) => {
    let last: string | null = null;
    for (const [at, verdict] of gates) {
      if (at > t) break;
      last = verdict;
    }
    return last === "red";
  };

  const layers: Layer[] = tests.map(([a, z]) => [3, a, z, "T"]);
  for (const [a, z] of runs) if (z > a) layers.push([2, a, z, redBefore(a) ? "F" : "B"]);
  for (const [a, z] of parks) if (z > a) layers.push([1, a, z, "W"]);
  const starts = tests.map((t) => t[0]).sort((a, b) => a - b);
  for (const [, z] of partial ? [] : runs) {
    const next = starts.find((s) => s >= z);
    const busyAgain = runs.some(([b]) => z <= b && b < (next ?? 0));
    if (next && !busyAgain) layers.push([1, z, next, "W"]);
  }
  return flatten(layers);
}
