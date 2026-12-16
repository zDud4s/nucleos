// @vitest-environment node
import { describe, expect, it } from "vitest";
import {
  ALWAYS_FULL,
  FUTURE_DASH,
  GLYPHS,
  LINK_BLOCKED,
  LINK_NEUTRAL,
  MIN_OPACITY,
  RESCUE_GAP_DEG,
  SELECTION_CYAN,
  STATE_HUE,
  TICK_GAP_DEG,
  TIME_MARKS,
  arcPath,
  dashFor,
  deadlineFraction,
  effectiveState,
  hueFor,
  isAllowedGlyph,
  isOctilinear,
  linkColor,
  logPosition,
  octilinearPath,
  octilinearVertices,
  opacityForAge,
  plusGlyph,
  tickSegments,
  timeMarks,
  timeX,
  trackSpan,
} from "./encoding";

const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;

describe("state hues", () => {
  it("never use the selection cyan", () => {
    for (const hue of Object.values(STATE_HUE)) expect(hue.toLowerCase()).not.toBe(SELECTION_CYAN);
    expect(LINK_BLOCKED.toLowerCase()).not.toBe(SELECTION_CYAN);
    expect(LINK_NEUTRAL.toLowerCase()).not.toBe(SELECTION_CYAN);
  });

  it("gives stuck its own orange, used by no other state", () => {
    const others = Object.entries(STATE_HUE).filter(([k]) => k !== "stuck");
    for (const [, hue] of others) expect(hue).not.toBe(STATE_HUE.stuck);
    expect(hueFor("stuck")).toBe(STATE_HUE.stuck);
  });

  it("colours a link neutral unless it is blocked", () => {
    expect(linkColor(false)).toBe(LINK_NEUTRAL);
    expect(linkColor(true)).toBe(LINK_BLOCKED);
  });

  it("only a running item that made no progress becomes stuck", () => {
    expect(effectiveState("running", { stuck: true })).toBe("stuck");
    expect(effectiveState("waiting", { stuck: true })).toBe("waiting");
    expect(effectiveState("running")).toBe("running");
  });
});

describe("opacity by age", () => {
  it("is 1 when fresh and never drops below the floor", () => {
    expect(opacityForAge(0)).toBe(1);
    expect(opacityForAge(30 * DAY)).toBeCloseTo(MIN_OPACITY, 10);
    for (const age of [0, 1, MIN, HOUR, DAY, 1e12, Infinity, NaN, -5]) {
      const o = opacityForAge(age);
      expect(o).toBeGreaterThanOrEqual(MIN_OPACITY);
      expect(o).toBeLessThanOrEqual(1);
    }
  });

  it("floor is 0.5, not the old 0.35", () => {
    expect(MIN_OPACITY).toBe(0.5);
  });

  it("is monotonic: older never looks stronger", () => {
    let prev = 2;
    for (const age of [0, 1000, 10_000, MIN, 10 * MIN, HOUR, 6 * HOUR, DAY, 5 * DAY]) {
      const o = opacityForAge(age);
      expect(o).toBeLessThanOrEqual(prev);
      prev = o;
    }
  });

  it("is always 1 for live and for waiting, whatever the age", () => {
    expect(opacityForAge(30 * DAY, { live: true })).toBe(1);
    expect(opacityForAge(30 * DAY, { state: "waiting" })).toBe(1);
    expect(opacityForAge(30 * DAY, { state: "running" })).toBe(1);
    expect(ALWAYS_FULL.has("waiting")).toBe(true);
    expect(opacityForAge(30 * DAY, { state: "done" })).toBeCloseTo(MIN_OPACITY, 10);
  });
});

describe("log time scale", () => {
  it("has the marks 1m · 10m · 1h · 1d in order", () => {
    expect(TIME_MARKS.map((m) => m.label)).toEqual(["1m", "10m", "1h", "1d"]);
    expect(TIME_MARKS.map((m) => m.ms)).toEqual([MIN, 10 * MIN, HOUR, DAY]);
  });

  it("is monotonic and bounded 0..1", () => {
    let prev = -1;
    for (const age of [0, 1, 1000, MIN, 10 * MIN, HOUR, DAY, 10 * DAY]) {
      const p = logPosition(age);
      expect(p).toBeGreaterThanOrEqual(prev);
      expect(p).toBeGreaterThanOrEqual(0);
      expect(p).toBeLessThanOrEqual(1);
      prev = p;
    }
    expect(logPosition(0)).toBe(0);
    expect(logPosition(DAY)).toBeCloseTo(1, 10);
  });

  it("is not linear: the recent is spread out, the old compressed", () => {
    expect(logPosition(HOUR)).toBeGreaterThan(logPosition(DAY) / 24);
    expect(logPosition(10 * MIN) - logPosition(MIN)).toBeGreaterThan(logPosition(DAY) - logPosition(23 * HOUR));
  });

  it("puts now at the right edge and keeps the marks ordered right to left", () => {
    expect(timeX(0, 400)).toBe(400);
    expect(timeX(10 * DAY, 400)).toBeCloseTo(0, 6);
    const xs = timeMarks(400).map((m) => m.x);
    expect(xs).toEqual([...xs].sort((a, b) => b - a));
    expect(new Set(xs).size).toBe(4);
    for (const x of xs) {
      expect(x).toBeGreaterThanOrEqual(0);
      expect(x).toBeLessThanOrEqual(400);
    }
  });
});

describe("octilinear links", () => {
  const cases: Array<[number, number, number, number]> = [
    [0, 0, 100, 0],
    [0, 0, 100, 40],
    [0, 40, 100, 0],
    [0, 0, 30, 50],
    [10, 90, 14, 10],
    [0, 0, 0, 20],
    [100, 0, 0, 40],
    [30, 0, 0, 50],
  ];

  it("only uses horizontal, vertical and 45° segments", () => {
    for (const [ax, ay, bx, by] of cases) {
      const pts = octilinearVertices({ x: ax, y: ay }, { x: bx, y: by });
      expect(isOctilinear(pts), JSON.stringify([ax, ay, bx, by])).toBe(true);
      expect(pts[0]).toEqual({ x: ax, y: ay });
      expect(pts[pts.length - 1]).toEqual({ x: bx, y: by });
    }
  });

  it("is horizontal, diagonal, horizontal when there is room", () => {
    const pts = octilinearVertices({ x: 0, y: 0 }, { x: 100, y: 40 });
    expect(pts).toEqual([
      { x: 0, y: 0 },
      { x: 30, y: 0 },
      { x: 70, y: 40 },
      { x: 100, y: 40 },
    ]);
  });

  it("detects a non-octilinear polyline", () => {
    expect(isOctilinear([{ x: 0, y: 0 }, { x: 10, y: 3 }])).toBe(false);
  });

  it("rounds corners with quadratic curves and ends exactly on the target", () => {
    const d = octilinearPath({ x: 0, y: 0 }, { x: 100, y: 40 });
    expect(d.startsWith("M0 0")).toBe(true);
    expect(d).toContain("Q");
    expect(d.endsWith("L100 40")).toBe(true);
    expect(octilinearPath({ x: 0, y: 0 }, { x: 100, y: 0 })).toBe("M0 0 L100 0");
  });

  it("clamps the radius on short legs", () => {
    const d = octilinearPath({ x: 0, y: 0 }, { x: 42, y: 40 }, 50);
    expect(d).not.toContain("NaN");
  });
});

describe("arcs", () => {
  it("emits nothing for an empty span and splits a full turn in two", () => {
    expect(arcPath(0, 0, 10, 0, 0)).toBe("");
    const full = arcPath(0, 0, 10, 0, 360);
    expect(full.match(/A/g)?.length).toBe(2);
  });

  it("makes one tick per phase with the first `done` filled", () => {
    const segs = tickSegments(5, 2);
    expect(segs).toHaveLength(5);
    expect(segs.map((s) => s.filled)).toEqual([true, true, false, false, false]);
    expect(segs.every((s) => !s.rescue)).toBe(true);
    for (let i = 1; i < segs.length; i++) expect(segs[i].start - segs[i - 1].end).toBeCloseTo(TICK_GAP_DEG, 6);
    expect(segs[segs.length - 1].end).toBeLessThanOrEqual(360);
  });

  it("sets the rescue tick apart with a bigger gap", () => {
    const segs = tickSegments(4, 3, { rescue: true });
    expect(segs[3].rescue).toBe(true);
    expect(segs.slice(0, 3).every((s) => !s.rescue)).toBe(true);
    expect(segs[1].start - segs[0].end).toBeCloseTo(TICK_GAP_DEG, 6);
    expect(segs[3].start - segs[2].end).toBeCloseTo(RESCUE_GAP_DEG, 6);
    expect(360 + segs[0].start - segs[3].end).toBeCloseTo(TICK_GAP_DEG, 6);
    expect(RESCUE_GAP_DEG).toBeGreaterThan(TICK_GAP_DEG);
  });

  it("has no ticks for zero phases", () => {
    expect(tickSegments(0, 0)).toEqual([]);
  });

  it("track span is a clamped fraction of the circle", () => {
    expect(trackSpan(0)).toEqual({ start: 0, end: 0 });
    expect(trackSpan(0.5).end).toBe(180);
    expect(trackSpan(2).end).toBe(360);
    expect(trackSpan(-1).end).toBe(0);
    expect(trackSpan(NaN).end).toBe(0);
  });

  it("a deadline track empties instead of filling", () => {
    expect(deadlineFraction(0, 100)).toBe(1);
    expect(deadlineFraction(25, 100)).toBe(0.75);
    expect(deadlineFraction(200, 100)).toBe(0);
    expect(deadlineFraction(5, 0)).toBe(0);
  });
});

describe("glyphs and dash", () => {
  it("allows only ✓ ✕ ? and +k", () => {
    expect(Object.values(GLYPHS)).toEqual(["✓", "✕", "?"]);
    for (const ok of ["✓", "✕", "?", "+1", "+12"]) expect(isAllowedGlyph(ok)).toBe(true);
    for (const bad of ["!", "★", "+", "+x", "ok", ""]) expect(isAllowedGlyph(bad)).toBe(false);
    expect(plusGlyph(3)).toBe("+3");
    expect(plusGlyph(-4)).toBe("+0");
  });

  it("dashes only what is not real yet", () => {
    expect(dashFor(true)).toBeUndefined();
    expect(dashFor(false)).toBe(FUTURE_DASH);
  });
});
