// Life: light travels only when something really started or finished.
import type { LivingData } from "../types";
import { TEAL, ease, type Point } from "./base";
import { comet } from "./draw";
import { toScreen } from "./geometry";
import { routeTo } from "./motion";
import type { Engine } from "./state";

export interface Pulse {
  id: string;
  /** 1: outward, something started; -1: inward, something finished. */
  dir: 1 | -1;
  pts: Point[] | null;
  t0: number;
  ms: number;
}

export function runningSet(d: LivingData) {
  const out = new Map<string, string>();
  for (const p of d.projects)
    for (const t of p.trees) {
      for (const r of t.runs) out.set("l:" + r.id, "t:" + t.id);
      for (const b of t.branches) for (const r of b.runs) out.set("l:" + r.id, "b:" + t.id + "/" + b.id);
    }
  for (const x of d.top) {
    out.set("x:" + x.id, x.kind === "master" ? "daemon" : x.kind === "test" && !x.project ? "x:loose" : "p:" + x.project);
    for (const c of x.subs) out.set("x:" + c.id, "p:" + x.project);
  }
  return out;
}

function pathFor(e: Engine, id: string, fallback: string) {
  const route = routeTo(e, id) || routeTo(e, fallback) || routeTo(e, fallback.replace(/^b:(.*)\/[^/]*$/, "t:$1"));
  return route && route.length > 1 ? route : null;
}

type Fresh = Pick<Pulse, "id" | "dir" | "pts">;

/** Finishes are read from the old layout: call before the new one is made. */
export function beforeChange(e: Engine, next: Map<string, string>): Fresh[] {
  if (!e.running || !e.L) return [];
  const gone: Fresh[] = [];
  for (const [id, parent] of e.running) if (!next.has(id)) gone.push({ id, dir: -1, pts: pathFor(e, id, parent) });
  return gone;
}

/** Starts are read from the new layout: call after it is made. */
export function afterChange(e: Engine, next: Map<string, string>, gone: Fresh[]) {
  const now = performance.now();
  const started = e.running ? [...next].filter(([id]) => !e.running!.has(id)) : [];
  e.running = next;
  if (now < e.quietUntil) return;
  const fresh = gone.concat(started.map(([id, parent]) => ({ id, dir: 1 as const, pts: e.L ? pathFor(e, id, parent) : null })));
  fresh.forEach((p, i) => {
    if (e.animated) e.pulses.push({ ...p, t0: now + i * 120, ms: 1700 });
    else if (p.dir < 0) e.corePulse = now;
  });
}

export function drawPulses(e: Engine, A: number) {
  const now = performance.now();
  e.pulses = e.pulses.filter((p) => {
    const k = (now - p.t0) / p.ms;
    if (k < 0) return true;
    if (k >= 1) {
      if (p.dir < 0) e.corePulse = now;
      return false;
    }
    if (p.pts && e.animated) comet(e.ctx, toScreen(e.g, p.dir > 0 ? p.pts : [...p.pts].reverse()), ease(k), TEAL, A, 4.6);
    else if (p.dir < 0 && !p.pts) e.corePulse = p.t0;
    return true;
  });
}
