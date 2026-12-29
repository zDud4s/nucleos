// Test support: a canvas that records nothing and measures roughly, frames run by hand, and invented data.
import { vi } from "vitest";
import type { LivingData, LivingFeed, LivingProject, LivingTree, RingBranch, RingTree } from "../types";

const size = { w: 0, h: 0 };
export function stubSurface(w = 1400, h = 900) {
  size.w = w;
  size.h = h;
  const gradient = { addColorStop: () => {} };
  const contexts = new WeakMap<HTMLCanvasElement, unknown>();
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(function (this: HTMLCanvasElement) {
    let ctx = contexts.get(this);
    if (!ctx) {
      const state: Record<string | symbol, unknown> = { font: "400 12px x" };
      const own: Record<string, unknown> = {
        measureText: (s: string) => ({ width: s.length * parseFloat(/([\d.]+)px/.exec(String(state.font))![1]) * 0.55 }),
        createLinearGradient: () => gradient,
        createRadialGradient: () => gradient,
      };
      ctx = new Proxy(state, { get: (t, p) => (p in t ? t[p] : ((own[p as string] as unknown) ?? (() => {}))) });
      contexts.set(this, ctx);
    }
    return ctx as never;
  });
  vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockImplementation(() => size.w);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockImplementation(() => size.h);
}

/** Frames run only when the test asks for them. */
export function stubFrames() {
  const queue = new Map<number, FrameRequestCallback>();
  let next = 0;
  vi.stubGlobal("requestAnimationFrame", (f: FrameRequestCallback) => {
    queue.set(++next, f);
    return next;
  });
  vi.stubGlobal("cancelAnimationFrame", (id: number) => void queue.delete(id));
  return {
    pending: () => queue.size,
    run(at = performance.now()) {
      const due = [...queue.values()];
      queue.clear();
      for (const f of due) f(at);
    },
  };
}

export function stubMotion(reduced = false) {
  vi.stubGlobal("matchMedia", () => ({ matches: reduced }));
}

export const NOW = 1_800_000_000;

const branch = (key: string, over: Partial<RingBranch> = {}): RingBranch => ({
  key, name: "branch " + key, state: "building", group: "working", live: NOW - 600, done: false, text: "Building", t0: NOW - 1800, t1: null,
  parent: "root", segs: [[NOW - 1800, NOW - 900, "B"], [NOW - 900, NOW - 600, "T"]], gates: [[NOW - 600, "green"]], bad: null, ...over,
});

const past = (id: string, name: string, stuck: boolean, lines: number): RingTree => ({
  id, name, group: stuck ? "stuck" : "working", text: stuck ? "Stuck" : "Working", t0: NOW - 3600, segs: [[NOW - 3600, NOW - 60, "B"]],
  live: stuck ? null : NOW - 600, gates: null, bad: null, last: NOW - 60,
  kids: [branch("root", { name: "Main", parent: null }), ...Array.from({ length: lines }, (_, i) => branch("k" + i))],
});

export interface Shape {
  trees?: number;
  branches?: number;
  done?: number;
}

export function project(i: number, { trees = 2, branches = 2, done = 0 }: Shape = {}): LivingProject {
  const key = "proj" + i;
  const live: LivingTree[] = Array.from({ length: trees }, (_, t) => {
    const id = key + "-t" + t;
    return {
      id, project: key, name: "Tree " + t + " of " + key, stuck: t === 1, text: t === 1 ? "Stuck" : "Working", since: NOW - 3600, done: 1,
      runs: [],
      branches: Array.from({ length: branches }, (_, b) => ({
        id: "k" + b, node: "b:" + id + "/k" + b, name: "branch k" + b, state: "working" as const, text: "Building", since: NOW - 1800,
        runs: [{ id: "r:" + id + "-" + b, kind: "agent" as const, name: "Agent " + b, since: NOW - 600 }],
      })),
    };
  });
  return {
    key, name: "Project " + i, quiet: 0, trees: live,
    history: {
      trees: live.map((t, n) => past(t.id, t.name, n === 1, branches)),
      agents: [],
      done: Array.from({ length: done }, (_, d) => ({
        id: key + "-d" + d, name: "Finished " + d, since: NOW - 7200 - d * 60, until: NOW - 3000 - d * 60, merged: 1,
        branches: [{ name: "part", state: "merged", at: [NOW - 3500 - d * 60] }],
      })),
    },
  };
}

export const picture = (projects = 6, shape?: Shape): LivingData => ({
  projects: Array.from({ length: projects }, (_, i) => project(i, shape)),
  top: [],
  idleSessions: 2,
});

export const feedOf = (data: LivingData | undefined, over: Partial<LivingFeed> = {}): LivingFeed => ({
  now: NOW, age: data ? 1 : null, down: false, sources: {}, data, ...over,
});
