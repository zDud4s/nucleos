// Drawn positions ease towards the layout; the ways to the marks follow them.
import { GREY, ORANGE, TEAL, lerp, type Point } from "./base";
import { streamPts, sx, sy } from "./geometry";
import type { Mark } from "./marks";
import type { Engine } from "./state";

export function settle(e: Engine, dt: number) {
  const q = e.still.matches ? 1 : 1 - Math.exp(-dt * 6);
  for (const m of e.L!.marks) {
    let c = e.cur.get(m.id);
    if (!c) e.cur.set(m.id, (c = { x: m.x, y: m.y, a: e.still.matches ? 1 : 0 }));
    c.x = lerp(c.x, m.x, q);
    c.y = lerp(c.y, m.y, q);
    c.a = lerp(c.a, 1, q);
  }
  for (const id of e.cur.keys()) if (!e.L!.by.has(id)) e.cur.delete(id);
}

export const world = (e: Engine, m: Mark): Point => {
  const c = e.cur.get(m.id) || m;
  return [c.x, c.y];
};
export const screen = (e: Engine, m: Mark): Point => {
  const [x, y] = world(e, m);
  return [sx(e.g, x), sy(e.g, y)];
};

export function radius(e: Engine, m: Mark) {
  const u = e.g.u;
  switch (m.level) {
    case "daemon": return e.g.core;
    case "project":
    case "idle": return m.nr!;
    case "top": return (m.kind === "agent" ? 7 : 8) * u;
  }
  if (m.kind === "fold") return 8 * u;
  return m.level === "tree" ? 9 * (m.size || 1) * u : m.level === "branch" ? 5 * (m.size || 1) * u : 3.6 * u;
}

const lit = (e: Engine, id: string) => (!e.chain ? 1 : e.chain.has(id) ? 1 : 0.18);
export const alphaOf = (e: Engine, m: Mark) => (e.cur.get(m.id)?.a ?? 1) * lit(e, m.id);
export const RGB = (state: string) => (state === "stuck" ? ORANGE : state === "quiet" ? GREY : TEAL);

/** The way out to a mark, as points of the world; it follows the mark while that is still moving. */
export function linkOf(e: Engine, m: Mark, live: boolean): Point[] | null {
  if (!m.parent) return null;
  if (m.level === "project" || m.level === "idle") return streamPts(e.g, live ? world(e, m) : [m.x, m.y]);
  if (m.level === "top") return m.pk ? null : streamPts(e.g, live ? world(e, m) : [m.x, m.y]);
  const p = e.L!.by.get(m.parent);
  if (!p || !m.path) return null;
  if (!live) return m.path;
  const d = (k: Mark): Point => {
    const c = e.cur.get(k.id) || k;
    return [c.x - k.x, c.y - k.y];
  };
  const a = d(p);
  const z = d(m);
  const n = m.path.length - 1;
  return m.path.map((q, i) => [q[0] + lerp(a[0], z[0], i / n), q[1] + lerp(a[1], z[1], i / n)]);
}

export function routeTo(e: Engine, id: string): Point[] | null {
  const m = e.L!.by.get(id);
  if (!m) return null;
  if (m.level === "daemon") return [];
  if (m.level === "top" && m.pk) return streamPts(e.g, world(e, e.L!.by.get("p:" + m.pk)!), m.u);
  const up = m.parent === "daemon" ? [] : routeTo(e, m.parent!) || [];
  return up.concat(linkOf(e, m, true) || []);
}
