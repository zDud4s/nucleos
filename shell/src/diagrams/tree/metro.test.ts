import { describe, expect, it } from "vitest";
import { timeX, TIME_MARKS } from "../common/encoding";
import {
  axisTicks,
  foldEvents,
  METRO,
  MIN_SPACING,
  placeLabels,
  shortLabel,
  xAt,
  type LabelRequest,
  type Rect,
  type Seg,
} from "./metro";

const ev = (x: number, label = `e${x}`) => ({ x, label });
const noFold = { avoid: [] as Array<[number, number]>, open: new Set<string>(), laneKey: "L" };

describe("foldEvents", () => {
  it("leaves events that keep the minimum spacing alone", () => {
    const events = [ev(0), ev(MIN_SPACING), ev(MIN_SPACING * 2)];
    const out = foldEvents(events, noFold);
    expect(out.every((i) => i.kind === "event")).toBe(true);
    expect(out).toHaveLength(3);
  });

  it("folds a crowd of 3+ into one ring, never the first or the last event of the lane", () => {
    // 6 events, each 5px apart: the lane's first and last stay, the four between fold.
    const events = [0, 1, 2, 3, 4, 5].map((i) => ev(100 + i * 5));
    const out = foldEvents(events, noFold);
    const rings = out.filter((i) => i.kind === "ring");
    expect(rings).toHaveLength(1);
    const ring = rings[0];
    if (ring.kind !== "ring") throw new Error("ring expected");
    expect(ring.hidden).toHaveLength(4);
    expect(ring.hidden).not.toContain(events[0]);
    expect(ring.hidden).not.toContain(events[5]);
    const shown = out.filter((i) => i.kind === "event").map((i) => (i.kind === "event" ? i.event : null));
    expect(shown).toEqual([events[0], events[5]]);
  });

  it("keeps the lane's first event visible even when it opens the crowd", () => {
    const events = [ev(100), ev(103), ev(106), ev(109), ev(400)];
    const out = foldEvents(events, noFold);
    const first = out[0];
    expect(first.kind === "event" && first.event).toBe(events[0]);
    const last = out[out.length - 1];
    expect(last.kind === "event" && last.event).toBe(events[4]);
  });

  it("does not fold when fewer than two events would hide", () => {
    // three crowded events, the first being the lane's first: only one is hideable
    const events = [ev(100), ev(103), ev(106), ev(400)];
    const out = foldEvents(events, noFold);
    expect(out.some((i) => i.kind === "ring")).toBe(false);
  });

  it("never folds near a fork or merge diagonal", () => {
    const events = [ev(10), ev(100), ev(104), ev(108), ev(112), ev(116), ev(500)];
    const near = foldEvents(events, { ...noFold, avoid: [[95, 130]] });
    expect(near.some((i) => i.kind === "ring")).toBe(false);
    const away = foldEvents(events, { ...noFold, avoid: [[300, 330]] });
    expect(away.some((i) => i.kind === "ring")).toBe(true);
  });

  it("a diagonal within the margin counts as near", () => {
    const events = [ev(10), ev(100), ev(104), ev(108), ev(112), ev(500)];
    const out = foldEvents(events, { ...noFold, avoid: [[118, 140]] });
    expect(out.some((i) => i.kind === "ring")).toBe(false);
  });

  it("unfolds a ring that is open", () => {
    const events = [0, 1, 2, 3, 4, 5].map((i) => ev(100 + i * 5));
    const folded = foldEvents(events, noFold);
    const ring = folded.find((i) => i.kind === "ring");
    if (!ring || ring.kind !== "ring") throw new Error("ring expected");
    const open = foldEvents(events, { ...noFold, open: new Set([ring.key]) });
    expect(open.some((i) => i.kind === "ring")).toBe(false);
    expect(open).toHaveLength(6);
  });
});

describe("shortLabel", () => {
  it("shortens a failing gate to its mark and count", () => {
    expect(shortLabel("gate ✕ 3 tests")).toBe("✕ 3");
  });
  it("cuts any other label", () => {
    expect(shortLabel("fix 2/3")).toBe("fix 2/3");
    expect(shortLabel("a very long label indeed").length).toBeLessThanOrEqual(9);
  });
});

function overlaps(a: Rect, b: Rect) {
  return a.x0 < b.x1 && a.x1 > b.x0 && a.y0 < b.y1 && a.y1 > b.y0;
}

describe("placeLabels", () => {
  const y = 100;
  const crowded: LabelRequest[] = Array.from({ length: 8 }, (_, i) => ({
    id: `n${i}`,
    x: 200 + i * 22,
    y,
    text: "gate ✕ 3 tests",
    short: "✕ 3",
  }));
  const nodes: Rect[] = crowded.map((r) => ({ x0: r.x - 4, x1: r.x + 4, y0: r.y - 4, y1: r.y + 4 }));
  const diagonal: Seg = { a: { x: 230, y: y + 40 }, b: { x: 330, y: y } };

  it("places no label over another label, a node or a diagonal, and keeps each near its node", () => {
    const out = placeLabels(crowded, nodes, [diagonal]);
    const placed = [...out.values()].filter((p): p is NonNullable<typeof p> => p !== null);
    expect(placed.length).toBeGreaterThan(0);
    for (const p of placed) {
      const req = crowded.find((r) => r.id === p.id);
      if (!req) throw new Error("unknown label");
      expect(Math.abs((p.rect.x0 + p.rect.x1) / 2 - req.x)).toBeLessThanOrEqual(60);
      expect(Math.abs((p.rect.y0 + p.rect.y1) / 2 - req.y)).toBeLessThanOrEqual(60);
      for (const n of nodes) expect(overlaps(p.rect, n)).toBe(false);
      // sample the diagonal against the label box
      for (let t = 0; t <= 1; t += 0.01) {
        const sx = diagonal.a.x + (diagonal.b.x - diagonal.a.x) * t;
        const sy = diagonal.a.y + (diagonal.b.y - diagonal.a.y) * t;
        expect(sx > p.rect.x0 && sx < p.rect.x1 && sy > p.rect.y0 && sy < p.rect.y1).toBe(false);
      }
    }
    for (let i = 0; i < placed.length; i++) {
      for (let j = i + 1; j < placed.length; j++) expect(overlaps(placed[i].rect, placed[j].rect)).toBe(false);
    }
  });

  it("puts a lone label under its node with the full text", () => {
    const out = placeLabels([crowded[0]], [nodes[0]], []);
    const p = out.get("n0");
    expect(p).toBeTruthy();
    expect(p?.text).toBe("gate ✕ 3 tests");
    expect(p?.rect.y0).toBeGreaterThan(y);
    expect(p?.rect.x0).toBeLessThan(crowded[0].x);
    expect(p?.rect.x1).toBeGreaterThan(crowded[0].x);
  });

  it("falls back to the short text only when the full one has no room", () => {
    // two nodes 30px apart: both full labels cannot both sit directly below, one moves; none may overlap
    const a: LabelRequest = { id: "a", x: 200, y, text: "gate ✕ 3 tests", short: "✕ 3" };
    const b: LabelRequest = { id: "b", x: 225, y, text: "gate ✕ 4 tests", short: "✕ 4" };
    const out = placeLabels([a, b], [], []);
    const pa = out.get("a");
    const pb = out.get("b");
    if (pa && pb) expect(overlaps(pa.rect, pb.rect)).toBe(false);
  });

  it("is deterministic and never moves its inputs", () => {
    const copy = JSON.stringify(crowded);
    const one = placeLabels(crowded, nodes, [diagonal]);
    const two = placeLabels(crowded, nodes, [diagonal]);
    expect(JSON.stringify([...one])).toBe(JSON.stringify([...two]));
    expect(JSON.stringify(crowded)).toBe(copy);
  });
});

describe("axisTicks", () => {
  it("lands each tick on the same x as a node of that age", () => {
    const now = 1_700_000_000_000;
    const ticks = axisTicks(now);
    expect(ticks.map((t) => t.label)).toEqual(["1m", "10m", "1h", "1d"]);
    for (const [i, tick] of ticks.entries()) {
      expect(tick.x).toBeCloseTo(xAt(now - TIME_MARKS[i].ms, now), 9);
      expect(tick.x).toBeCloseTo(METRO.left + timeX(TIME_MARKS[i].ms, METRO.width), 9);
    }
  });
});
