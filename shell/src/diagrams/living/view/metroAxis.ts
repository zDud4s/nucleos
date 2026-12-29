// Time -> x, with long silences cut to a short break.
import { clamp, lerp } from "./base";
import type { Axis, Lane, Part } from "./metro";
import { clockOf, dayOf } from "./metroModel";

export function timeAxis(model: { trunk: Lane; lanes: Lane[]; now: number; ws?: number | null }, x0: number, x1: number): Axis {
  const spans: [number, number][] = [];
  for (const l of [model.trunk, ...model.lanes]) {
    if (l.t0 != null) spans.push([l.t0, l.t0]);
    for (const p of l.periods) if (p[2] !== "W") spans.push([p[0], Math.max(p[0], p[1])]);
    for (const s of l.stations) spans.push([s.t, s.t + (s.dur || 0)]);
    if (l.done && l.t1 != null) spans.push([l.t1, l.t1]);
  }
  spans.push([model.now, model.now]);
  if (model.ws) spans.push([model.ws, model.ws]);
  spans.sort((a, b) => a[0] - b[0]);
  const merged: [number, number][] = [];
  for (const [a, b] of spans) {
    const last = merged[merged.length - 1];
    if (last && a <= last[1]) last[1] = Math.max(last[1], b);
    else merged.push([a, b]);
  }
  const total = merged[merged.length - 1][1] - merged[0][0];
  const busy = merged.reduce((v, s) => v + s[1] - s[0], 0);
  /* a line still being read may only look silent: no break is claimed until it is in */
  const reading = [model.trunk, ...model.lanes].some((l) => l.partial);
  let cap = reading ? Infinity : Math.max(900, Math.min(total * 0.06, Math.max(busy, 3600) * 0.25));
  let parts: Part[];
  for (;;) {
    parts = [{ a: merged[0][0], b: merged[0][1], xa: 0, xb: 0 }];
    for (let i = 1; i < merged.length; i++) {
      const last = parts[parts.length - 1];
      const [a, b] = merged[i];
      if (a - last.b > cap) parts.push({ a: a - Math.min(cap * 0.15, 600), b, gap: a - last.b, xa: 0, xb: 0 });
      else last.b = Math.max(last.b, b);
    }
    /* more than a handful of breaks would itself be noise */
    if (parts.length <= 8) break;
    cap *= 1.4;
  }
  if (parts[0].b === parts[0].a) parts[0].a -= 600;
  const BREAK = Math.min(34, ((x1 - x0) * 0.3) / Math.max(1, parts.length - 1));
  const len = parts.reduce((v, p) => v + Math.max(p.b - p.a, total * 0.004), 0);
  const room = x1 - x0 - BREAK * (parts.length - 1);
  let x = x0;
  for (const p of parts) {
    p.xa = x;
    p.xb = x + (room * Math.max(p.b - p.a, total * 0.004)) / len;
    x = p.xb + BREAK;
  }
  const X = (t: number) => {
    for (let i = 0; i < parts.length; i++) {
      const p = parts[i];
      if (t > p.b) continue;
      if (t >= p.a || !i) return lerp(p.xa, p.xb, clamp((t - p.a) / (p.b - p.a || 1), 0, 1));
      const q = parts[i - 1];
      return lerp(q.xb, p.xa, clamp((t - q.b) / (p.a - q.b || 1), 0, 1));
    }
    return x1;
  };
  return { X, parts, BREAK };
}

const STEPS = [300, 900, 1800, 3600, 7200, 10800, 21600, 43200, 86400, 172800, 604800];

export function ticksOf(axis: Axis, now: number, x1: number, width: (s: string) => number) {
  const out: { t: number; x: number; text: string }[] = [];
  const zone = new Date(now * 1000).getTimezoneOffset() * 60;
  let lastRight = -1e9;
  let lastDay = "";
  for (const p of axis.parts) {
    const perPx = (p.b - p.a) / Math.max(1, p.xb - p.xa);
    const step = STEPS.find((s) => s / perPx >= 90) || STEPS[STEPS.length - 1];
    let list: number[] = [];
    for (let t = Math.ceil((p.a - zone) / step) * step + zone; t <= p.b; t += step) list.push(t);
    if (!list.length) list = [Math.round((p.a + p.b) / 2 / 60) * 60];
    for (const t of list) {
      const x = axis.X(t);
      const day = dayOf(t);
      const text = (day !== lastDay && day !== dayOf(now)) || (lastDay && day !== lastDay) ? day + " " + clockOf(t) : clockOf(t);
      const w = width(text);
      if (x - w / 2 < lastRight + 14 || x - w / 2 < 4 || x + w / 2 > x1 - 24) continue;
      out.push({ t, x, text });
      lastRight = x + w / 2;
      lastDay = day;
    }
  }
  return out;
}
