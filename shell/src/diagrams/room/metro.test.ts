import { describe, expect, it } from "vitest";
import { metroScene, type MetroTree } from "./metro";

const NOW = 1_800_000_000_000;
const M = 60e3;

const tree: MetroTree = {
  nodes: [
    { id: "root", name: "Tree", parent: null, state: "running", kind: "root", hist: [["running", NOW - 90 * M]] },
    { id: "a", name: "branch-a", parent: "root", state: "merged", kind: "leaf", hist: [["queued", NOW - 80 * M], ["building", NOW - 70 * M], ["gating", NOW - 40 * M], ["green", NOW - 35 * M], ["merged", NOW - 30 * M]] },
    { id: "b", name: "branch-b", parent: "root", state: "gating", kind: "leaf", hist: [["queued", NOW - 20 * M], ["building", NOW - 15 * M], ["gating", NOW - 2 * M]] },
  ],
  planned: [{ id: "c", name: "branch-c" }],
};

describe("metroScene", () => {
  const sc = metroScene({ id: "it1", stage: "build" }, tree, NOW);

  it("returns a metro scene with nodes and paths", () => {
    expect(sc.metro).toBe(true);
    expect(sc.nodes.length).toBeGreaterThan(3);
    expect((sc.paths ?? []).length).toBeGreaterThan(2);
    expect(sc.nodes.some((n) => n.key === "m-root")).toBe(true);
    expect(sc.nodes.some((n) => n.key === "m-p-c")).toBe(true);
  });

  it("every clickable node goes through [stage, itemId, branch]", () => {
    const goes = sc.nodes.filter((n) => n.go);
    expect(goes.length).toBeGreaterThan(0);
    for (const n of goes) {
      expect(n.go?.[0]).toBe("build");
      expect(n.go?.[1]).toBe("it1");
    }
  });

  it("x is monotone with time within a lane", () => {
    // branch-b events: queued(start) < building < gating
    const xs = sc.nodes.filter((n) => n.key.startsWith("m-e-b-") || n.key === "m-s-b").sort((p, q) => p.x - q.x);
    const evs = sc.nodes.filter((n) => n.key.startsWith("m-e-b-")).sort((p, q) => +p.key.split("-")[3] - +q.key.split("-")[3]);
    for (let i = 1; i < evs.length; i++) expect(evs[i].x).toBeGreaterThan(evs[i - 1].x);
    expect(xs.length).toBeGreaterThan(0);
  });
});

describe("metroScene with an orchestrator that only opened", () => {
  it("keeps every node inside the map", () => {
    const nested: MetroTree = {
      nodes: [
        { id: "root", name: "Tree", parent: null, state: "running", kind: "root", hist: [["open", NOW - 90 * M]] },
        { id: "orch", name: "area", parent: "root", state: "open", kind: "orchestrator", hist: [["open", NOW - 60 * M]] },
        { id: "leaf", name: "api", parent: "orch", state: "gating", kind: "leaf", hist: [["open", NOW - 50 * M], ["gating", NOW - 5 * M]] },
      ],
      planned: [],
    };
    const sc = metroScene({ id: "it1", stage: "build" }, nested, NOW);
    const w = sc.bb?.[2] ?? 0;
    expect(w).toBeGreaterThan(0);
    for (const n of sc.nodes) expect(n.x).toBeLessThanOrEqual(w);
  });
});
