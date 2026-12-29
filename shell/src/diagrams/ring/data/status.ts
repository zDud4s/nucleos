/** Honest freshness: how old the picture is, and what each of its sources last said. */
import type { RingFeed, RingSource } from "../types";

export interface SourceState {
  /** When the last good answer was read, epoch seconds. */
  good: number | null;
  error: string | null;
}

/** The journal is read once a minute by design, so it may be this much older than the rest. */
const TREES_ALLOWANCE = 90;

const tenth = (x: number) => Math.round(x * 10) / 10;

export function status(sources: ReadonlyMap<string, SourceState>, drawn: boolean, now: number): Pick<RingFeed, "now" | "age" | "down" | "sources"> {
  const out: Record<string, RingSource> = {};
  for (const [name, s] of sources) out[name] = { age: s.good === null ? null : tenth(now - s.good), error: s.error };
  // The picture is as old as the oldest of what it is made of.
  const ages = ["checks", "agents", "trees"].map((n) => {
    const good = sources.get(n)?.good;
    return good == null ? null : now - good;
  });
  let age: number | null = null;
  if (drawn && ages.every((a) => a !== null)) age = tenth(Math.max(0, ages[0]!, ages[1]!, ages[2]! - TREES_ALLOWANCE));
  return { now, age, down: sources.get("checks")?.error === "down", sources: out };
}

/** What of a feed is worth telling the screen about again. */
export const feedMark = (f: RingFeed) =>
  JSON.stringify([f.v, f.down, f.age === null ? null : Math.floor(f.age), Object.entries(f.sources).map(([k, s]) => [k, s.error])]);
