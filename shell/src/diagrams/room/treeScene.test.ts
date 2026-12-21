// @vitest-environment node
import { describe, expect, it } from "vitest";
import type { Tree } from "../../data/trees";
import type { NodeTree, TreeJob } from "../tree/data";
import { buildTree } from "../tree/model";
import { metroScene } from "./metro";
import { afterOf, openTrees, ROOT_ID, sceneBuild, toMetroTree, waitOf } from "./treeScene";

const NOW = Date.parse("2026-12-16T12:00:00Z");

function job(overrides: Partial<TreeJob> = {}): TreeJob {
  return {
    id: "t1",
    root_node_id: "r",
    project_id: "p",
    feature_branch: "spec/x",
    state: "running",
    waiting_after: null,
    manifest: {
      branches: {
        area: { name: "area", state: "open", node_id: "o" },
        api: { name: "api", state: "gating", node_id: "a", parent: "area" },
        ui: { name: "ui", state: "queued", parent: "area" },
      },
    },
    pending_starts: [],
    open_decisions: [],
    ...overrides,
  };
}

const nodes: NodeTree = {
  root_id: "r",
  nodes: [
    { id: "r", parent_id: null, depth: 0, kind: "root", title: "goal", status: "active" },
    { id: "o", parent_id: "r", depth: 1, kind: "orchestrator", title: "area", status: "active" },
    { id: "a", parent_id: "o", depth: 2, kind: "leaf", title: "api", status: "done" },
  ],
};

function tree(id: string, overrides: Partial<Tree> = {}): Tree {
  return {
    id,
    title: `Tree ${id}`,
    has_title: true,
    purpose: null,
    state: "running",
    created_at: `2026-12-16T10:0${id.length}:00Z`,
    waiting: null,
    cost: { runs: 0, usd: 0, unmeasured_runs: 0 },
    branches: [],
    ...overrides,
  };
}

describe("toMetroTree", () => {
  it("makes the root, one lane per branch and the queued starts as planned lanes", () => {
    const withPlan = job({ pending_starts: [{ name: "docs" }] as TreeJob["pending_starts"] });
    const metro = toMetroTree(withPlan, buildTree(withPlan, nodes, NOW), NOW);
    expect(metro.nodes[0]).toMatchObject({ id: ROOT_ID, name: "spec/x", parent: null, kind: "root" });
    expect(metro.nodes.map((n) => n.id).sort()).toEqual(["api", "area", "root", "ui"].sort());
    expect(metro.planned.map((p) => p.name)).toEqual(["docs"]);
  });

  it("hangs a lane on its nearest ancestor with a branch, and marks the one with children as orchestrating", () => {
    const j = job();
    const metro = toMetroTree(j, buildTree(j, nodes, NOW), NOW);
    const byId = new Map(metro.nodes.map((n) => [n.id, n]));
    expect(byId.get("area")?.parent).toBe(ROOT_ID);
    expect(byId.get("api")?.parent).toBe("area");
    expect(byId.get("area")?.kind).toBe("orch");
    expect(byId.get("api")?.kind).toBe("leaf");
  });

  it("ends a settled branch's history on its state, opens every history", () => {
    const j = job({ manifest: { branches: { api: { name: "api", state: "merged", node_id: "a" } } } });
    const lane = toMetroTree(j, buildTree(j, nodes, NOW), NOW).nodes.find((n) => n.id === "api")!;
    expect(lane.hist[0][0]).toBe("open");
    expect(lane.hist[lane.hist.length - 1][0]).toBe("merged");
    const times = lane.hist.map((h) => h[1]);
    expect([...times].sort((a, b) => a - b)).toEqual(times);
  });

  it("draws into a metro scene that opens a branch through [build, tree, branch]", () => {
    const j = job();
    const sc = metroScene({ id: "t1", stage: "build" }, toMetroTree(j, buildTree(j, nodes, NOW), NOW), NOW);
    expect(sc.metro).toBe(true);
    const goes = sc.nodes.filter((n) => n.go).map((n) => n.go);
    expect(goes.length).toBeGreaterThan(0);
    expect(goes.every((g) => g?.[0] === "build" && g[1] === "t1")).toBe(true);
  });
});

describe("waitOf", () => {
  it("is null without a question, else carries the question as the wait", () => {
    const plain = buildTree(job(), nodes, NOW).find((n) => n.key === "a")!;
    expect(waitOf(plain, "api")).toBeNull();
    const asked = job({ open_decisions: [{ id: "d1", branch: "api", node_id: "a", question: "Keep it?" }] });
    const parked = buildTree(asked, nodes, NOW).find((n) => n.key === "a")!;
    expect(waitOf(parked, "api")).toMatchObject({ fam: "Tree decision", title: "Keep it?" });
  });
});

describe("sceneBuild", () => {
  it("shows one circle per open tree and none for a finished one", () => {
    const trees = [tree("a"), tree("bb", { state: "finished" }), tree("ccc", { state: "abandoned" })];
    expect(openTrees(trees).map((t) => t.id)).toEqual(["a"]);
    const sc = sceneBuild(trees, new Map());
    expect(sc.nodes.map((n) => n.key)).toEqual(["it-a"]);
    expect(sc.nodes[0].go).toEqual(["build", "a"]);
  });

  it("puts a tree held behind another one column right, at its y, joined by a dependency edge", () => {
    const trees = [tree("a"), tree("bb")];
    const jobs = new Map<string, TreeJob>([
      ["a", job({ id: "a" })],
      ["bb", job({ id: "bb", waiting_after: { tree: "a" } as TreeJob["waiting_after"] })],
    ]);
    expect(afterOf(jobs.get("bb"))).toBe("a");
    const sc = sceneBuild(trees, jobs);
    const [a, b] = ["it-a", "it-bb"].map((k) => sc.nodes.find((n) => n.key === k)!);
    expect(b.x).toBeGreaterThan(a.x);
    expect(b.y).toBe(a.y);
    expect(b.hue).toBe("off");
    expect(sc.edges).toEqual([{ key: "dep-bb", a: "it-a", b: "it-bb", cls: "dep" }]);
  });

  it("marks a tree parked on the owner as waiting", () => {
    const parked = tree("a", { waiting: { question: "?" } as unknown as Tree["waiting"] });
    const [n] = sceneBuild([parked], new Map()).nodes;
    expect(n.wait).toBe(true);
    expect(n.hue).toBe("pending");
  });
});
