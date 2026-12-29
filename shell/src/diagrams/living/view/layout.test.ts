// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { overlaps } from "./text";
import { hexVerts, sx, sy } from "./geometry";
import { placeLabels, trunkAfter } from "./labels";
import { layoutRadial } from "./layoutRadial";
import { layoutMetro } from "./metroLayout";
import { drawMetro } from "./paintMetro";
import { describeMetro } from "./pointer";
import { Engine } from "./state";
import { NOW, picture, stubSurface, type Shape } from "./testing";

const SIZES = [[1000, 620], [1400, 900], [1920, 1080], [2560, 900]] as const;

function engine(W: number, H: number) {
  const e = new Engine(document.createElement("canvas").getContext("2d")!, { matches: true });
  e.W = W;
  e.H = H;
  return e;
}

beforeEach(() => {
  localStorage.clear();
  stubSurface();
});
afterEach(() => vi.restoreAllMocks());

describe("overview layout", () => {
  it.each(SIZES)("draws a regular hexagon under one scale at %i x %i", (W, H) => {
    const e = engine(W, H);
    layoutRadial(picture(6), e.g, e, e.order);
    const v = hexVerts(e.g, e.g.R);
    for (let i = 0; i < 6; i++) {
      const [a, b] = [v[i], v[(i + 1) % 6]];
      expect(Math.hypot(a[0] - b[0], a[1] - b[1])).toBeCloseTo(e.g.R, 6);
      expect(Math.hypot(a[0] - sx(e.g, 0), a[1] - sy(e.g, 0))).toBeCloseTo(e.g.R, 6);
    }
  });

  const cases: [number, Shape][] = [[1, { trees: 3, branches: 2 }], [6, { trees: 2, branches: 1 }], [20, { trees: 1, branches: 1 }]];
  it.each(cases)("keeps labels apart and marks on screen with %i projects", (count, shape) => {
    for (const [W, H] of [[1400, 900], [1920, 1080]]) {
      const e = engine(W, H);
      const L = layoutRadial(picture(count, shape), e.g, e, e.order);
      expect(L.marks.filter((m) => m.level === "project")).toHaveLength(count);
      for (const m of L.marks) {
        expect(sx(e.g, m.x), m.id).toBeGreaterThanOrEqual(0);
        expect(sx(e.g, m.x), m.id).toBeLessThanOrEqual(W);
        expect(sy(e.g, m.y), m.id).toBeGreaterThanOrEqual(0);
        expect(sy(e.g, m.y), m.id).toBeLessThanOrEqual(H);
      }
      const boxes = placeLabels(L, e.g, W, e.measure).map((l) => {
        const m = L.by.get(l.id)!;
        return { id: l.id, x: sx(e.g, m.x) + l.dx, y: sy(e.g, m.y) + l.dy, w: l.box.w, h: l.box.h };
      });
      const clashes = boxes.flatMap((a, i) => boxes.slice(i + 1).filter((b) => overlaps(a, b)).map((b) => a.id + " x " + b.id));
      expect(clashes).toEqual([]);
    }
  });
});

describe("metro layout", () => {
  it.each([[1400, 900], [1400, 560], [1400, 2000]])("shows at most 11 rows and loses no line at %i x %i", (W, H) => {
    const e = engine(W, H);
    e.data = picture(1, { trees: 14, branches: 1, done: 9 });
    e.clock = NOW;
    e.got = performance.now();
    e.view = { project: "proj0", range: "all" };
    const M = layoutMetro(e)!;
    const drawn = M.lanes.filter((l) => !l.trunk).length;
    const folded = M.fold?.items.length ?? 0;
    expect(drawn + (M.fold ? 1 : 0)).toBeLessThanOrEqual(11);
    expect(drawn + folded + M.older).toBe(23);
  });

  it("counts what the window leaves behind", () => {
    const e = engine(1400, 900);
    e.data = picture(1, { trees: 1, done: 3 });
    e.data.projects[0].history.done.forEach((d) => {
      d.since -= 400_000;
      d.until -= 400_000;
    });
    e.clock = NOW;
    e.got = performance.now();
    e.view = { project: "proj0" };
    const M = layoutMetro(e)!;
    expect(M.older).toBe(3);
    expect(M.lanes.filter((l) => !l.trunk)).toHaveLength(1);
  });
});

describe("what must fit", () => {
  /* the app's canvas in a 1440 window */
  const W = 1146;

  it("keeps a project's counts short of the trunk, whole words only", () => {
    const e = engine(W, 800);
    const data = picture(3, { trees: 8, branches: 1 });
    data.top = data.projects.flatMap((p) =>
      [0, 1, 2, 3].map((i) => ({ id: p.key + i, kind: "session" as const, name: "Session", project: p.key, since: NOW - 60, subs: [] })),
    );
    const L = layoutRadial(data, e.g, e, e.order);
    const near = placeLabels(L, e.g, W, e.measure).filter((l) => [0, 3].includes(L.by.get(l.id)!.corner!) && L.by.get(l.id)!.level === "project");
    expect(near.length).toBeGreaterThan(0);
    for (const label of near) {
      const m = L.by.get(label.id)!;
      const left = sx(e.g, m.x) + label.dx;
      const [head, row] = label.lines;
      const top = sy(e.g, m.y) + label.dy + head.size + 4;
      const right = left + 3 + e.measure.width(row.text, row.size, row.weight);
      expect(right).toBeLessThan(trunkAfter(L, e.g, left, top, top + row.size + 4) - 5);
      expect(row.parts!.map((p) => p[1])).toContain("s");
      for (const [text] of row.parts!) expect(text).toMatch(/^\d+ (agents?|testing|stuck|sessions?)$/);
    }
  });

  it("keeps the folded row's counts in the name column and all of them in the tooltip", () => {
    const e = engine(W, 1000);
    e.data = picture(1, { trees: 14, branches: 1, done: 40 });
    e.clock = NOW;
    e.got = performance.now();
    e.view = { project: "proj0", range: "all" };
    const said: [string, number][] = [];
    (e.ctx as { fillText: (s: string, x: number, y: number) => void }).fillText = (s, x) => void said.push([s, x]);
    e.M = layoutMetro(e)!;
    drawMetro(e, performance.now(), 1, true);
    const fold = e.M.fold!;
    const row = said.find(([s]) => s !== "" && fold.state.startsWith(s))!;
    expect(row[0]).not.toBe(fold.state);
    expect(fold.state.split(" · ")).toEqual(expect.arrayContaining(row[0].split(" · ")));
    expect(row[1]).toBe(e.M.x1 + 16);
    expect(describeMetro(e.M, { lane: "fold", l: fold })[1]).toContain(fold.state);
  });

  it("draws no idle stretch on a line whose records are not all read", () => {
    const solid = (partial: boolean) => {
      const e = engine(W, 800);
      e.data = picture(1, { trees: 1, branches: 1 });
      const tree = e.data.projects[0].history.trees[0];
      Object.assign(tree, { group: "quiet", live: null, partial });
      e.clock = NOW;
      e.got = performance.now();
      e.view = { project: "proj0", range: "all" };
      const lane = layoutMetro(e)!.lanes.find((l) => l.tid === tree.id)!;
      return lane.end - lane.solidTo;
    };
    expect(solid(false)).toBeGreaterThan(2);
    expect(solid(true)).toBe(0);
  });
});
