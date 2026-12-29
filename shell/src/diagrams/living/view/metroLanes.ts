// Where each line runs: its height, how it forks off and falls back, and its badges.
import { GREY, ORANGE, TEAL, clamp, lerp, type Point } from "./base";
import { bez } from "./draw";
import type { Axis, Badge, DrawnLane, Lane } from "./metro";

export interface Spread {
  list: Lane[];
  trunk: Lane;
  order: Lane[];
  yOf: Map<string, number>;
  X: Axis["X"];
  x0: number;
  x1: number;
  trunkY: number;
}

export function drawnLanes({ list, trunk, order, yOf, X, x0, x1, trunkY }: Spread): DrawnLane[] {
  /* a long fork curve only where no other one is close by: the rest leave with a short hook */
  const forks: number[] = [];
  const falls: number[] = [];
  const free = (taken: number[], x: number) => taken.every((v) => Math.abs(v - x) >= 34) && (taken.push(x), true);
  return [trunk, ...order].map((l) => {
    /* a parent that had already ended is on the main line by then: fork from there */
    const up = list.find((q) => q.key === l.parent);
    const gone = !!(up && up.done && l.t0 != null && up.t1 != null && up.t1 < l.t0);
    const y = yOf.get(l.key)!;
    const py = l.trunk ? y : ((gone ? null : yOf.get(l.parent!)) ?? trunkY);
    const notStarted = l.t0 == null;
    const xa = notStarted ? x1 - 46 : l.pre ? x0 : X(l.t0!);
    const xb = l.done ? Math.max(xa, X(l.t1!)) : x1;
    const span = Math.max(0, xb - xa);
    const side = py > y ? 1 : -1;
    const forked = !l.trunk && !l.agent && !l.pre && !notStarted;
    const s = Math.min(clamp(Math.abs(py - y) * 0.5, 22, 90), Math.max(10, span * 0.5));
    const full = forked && free(forks, xa);
    const rise: Point[] = !forked
      ? [[xa, y]]
      : full
        ? bez([xa, py], [xa + s * 0.5, py], [xa + s * 0.5, y], [xa + s, y], 14)
        : [[xa, y + side * 11], [xa + 10, y]];
    const start = rise[rise.length - 1][0];
    let end = Math.max(start + (l.agent ? 4 : 0), xb);
    const falling = !l.trunk && !l.agent && !l.ended && l.merged && xb - s - start >= 24 && free(falls, xb);
    const fall: Point[] = falling ? bez([Math.max(start, xb - s), y], [xb - s * 0.5, y], [xb - s * 0.5, py], [xb, py], 14) : [];
    if (fall.length) end = fall[0][0];
    const solidTo = l.trunk || l.done || l.running || l.stuck || l.partial ? end : clamp(X(l.last!), start, end);
    const yAt = (x: number) => {
      for (const c of [rise, fall])
        if (c.length > 1 && x >= c[0][0] && x <= c[c.length - 1][0]) {
          const i = c.findIndex((q) => q[0] >= x);
          const a = c[Math.max(0, i - 1)];
          const b = c[i];
          return lerp(a[1], b[1], clamp((x - a[0]) / (b[0] - a[0] || 1), 0, 1));
        }
      return y;
    };
    const rgb = l.stuck ? ORANGE : l.running ? TEAL : GREY;
    const pts: Point[] = [...rise, [end, y], ...fall];
    return { ...l, y, py, xa, xb, start, end, solidTo, full, rise, fall, rgb, pts, yAt, notStarted, marks: [] };
  });
}

const shownOf = (m: Badge) => {
  const events = m.items.filter((s) => s.kind !== "Started");
  return events.length ? events : m.items;
};

/** Stations, the close ones together, and no two badges touching. Fills `lanes[].marks`. */
export function placeBadges(lanes: DrawnLane[], X: Axis["X"], x1: number) {
  for (const l of lanes) {
    const at = l.stations.map((s) => ({ ...s, x: l.running ? Math.min(X(s.t), x1 - 19) : X(s.t) }));
    for (const s of at) {
      const last = l.marks[l.marks.length - 1];
      if (last && s.x - last.x < 20) last.items.push(s);
      else l.marks.push({ x: s.x, y: 0, items: [s], shown: [], start: false, lane: l.key, name: l.name, red: false, orange: false });
    }
    for (const m of l.marks) {
      /* a start is only a mark of its own when nothing else happened there */
      m.start = !m.items.some((s) => s.kind !== "Started");
      if (!l.full && !l.trunk && !l.agent && !l.pre) m.x = Math.max(m.x, l.start);
      m.y = m.start && l.full ? l.py : l.fall.length && m.x > l.fall[0][0] ? l.py : l.yAt(m.x);
    }
  }
  /* failures keep their place, the others join them */
  const red = (m: Badge) => Number(m.items.some((s) => s.red));
  const kept: Badge[] = [];
  const all = lanes.flatMap((l) => l.marks).sort((a, b) => red(b) - red(a) || Number(a.start) - Number(b.start) || a.x - b.x);
  for (const m of all) {
    const near = kept.find((k) => Math.abs(k.x - m.x) < 20 && Math.abs(k.y - m.y) < 20);
    if (!near) {
      kept.push(m);
      continue;
    }
    near.items = near.items.concat(m.items.map((s) => ({ ...s, what: s.what || (m.lane !== near.lane ? m.name : undefined) }))).sort((a, b) => a.t - b.t);
    m.gone = true;
  }
  for (const l of lanes) {
    l.marks = l.marks.filter((m) => !m.gone);
    for (const m of l.marks) {
      m.shown = shownOf(m);
      if (l.agent) m.shown = m.shown.slice(-1);
      m.red = m.shown.some((s) => s.red);
      m.orange = m.items.some((s) => s.orange);
    }
  }
}
