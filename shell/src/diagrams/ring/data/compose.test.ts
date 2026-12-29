import { describe, expect, it } from "vitest";
import { NOW_MARK } from "../types";
import { compose } from "./compose";
import { iso, journal, NOW, run, state, tree, unit } from "./fixtures";
import { linkage, unitKey } from "./linkage";

const red = (...ago: number[]) => ago.map((a) => ({ at: iso(a), verdict: "red" }));
const stuck = (n: number) => compose(state({ journal: [journal("alpha", { gates: red(...[2000, 1500, 1200].slice(0, n)) })] }), {}, NOW);

describe("linkage", () => {
  it("places a check by its ticket before its worktree, and never by a shared worktree", () => {
    const link = linkage({ alpha: tree() });
    expect(unitKey(unit({ origin: "verify", origin_id: 7, worktree: "C:/elsewhere" }), link)).toEqual(["alpha", "parser"]);
    expect(unitKey(unit(), link)).toEqual(["alpha", "parser"]);
    const shared = tree();
    shared.manifest.branches.root.worktree = shared.manifest.branches.parser.worktree;
    expect(unitKey(unit(), linkage({ alpha: shared }))).toBeNull();
  });
});

describe("groups", () => {
  it("is working while a branch is checked, and marks the start as is", () => {
    const got = compose(state({ queue: [unit()] }), {}, NOW);
    const [t] = got.metro.trees;
    expect(t.group).toBe("working");
    expect(t.text).toBe("Testing");
    expect(t.segs[t.segs.length - 1]).toEqual([NOW - 60, NOW_MARK, "T"]);
    expect(got.agents.spans).toEqual([{ place: "alpha/parser", k: "test", g: "core", a: NOW - 60, where: "" }]);
  });

  it("is stuck from the third red in a row, not before", () => {
    expect(stuck(2).metro.trees[0].group).toBe("quiet");
    const [t] = stuck(3).metro.trees;
    expect(t.group).toBe("stuck");
    expect(t.text).toBe("Failed 3 times, stopped 20m ago");
    expect(t.bad).toEqual([NOW - 2000, NOW - 1200]);
    expect(stuck(3).net.counts).toEqual({ working: 0, stuck: 1, quiet: 0 });
  });

  it("says fixing for an agent after a red verdict", () => {
    const got = compose(
      state({ journal: [journal("alpha", { gates: red(500) })], runs: [run(3, { kind: "tree", tree_id: "alpha", node_id: "n-parser" })] }),
      {},
      NOW,
    );
    expect(got.metro.trees[0].text).toBe("Fixing, 2nd try");
    const { segs } = got.metro.trees[0];
    expect(segs[segs.length - 1]).toEqual([NOW - 120, NOW_MARK, "F"]);
  });
});

describe("what is shown on master", () => {
  const onCore = (d: ReturnType<typeof compose>) => d.net.nodes.filter((n) => n.on === "p").map((n) => n.id);

  it("never puts a tree's run there while its tree is not read", () => {
    const got = compose(state({ runs: [run(9, { kind: "tree", tree_id: "newborn", node_id: "n-new" })] }), {}, NOW);
    expect(got.agents.spans).toEqual([]);
    expect(got.net.nodes.some((n) => n.id === "r:9")).toBe(false);
  });

  it("puts a run of an unnamed node of a known tree on that tree", () => {
    const got = compose(state({ runs: [run(9, { kind: "tree", tree_id: "alpha", node_id: "n-leaf" })] }), {}, NOW);
    expect(got.agents.spans.map((s) => s.place)).toEqual(["alpha"]);
    expect(got.net.nodes.find((n) => n.id === "r:9")?.on).toBe("b:alpha/root");
  });

  it("holds a just started run with no part_of, and lists an older one without lighting the core", () => {
    expect(compose(state({ runs: [run(9, null, 3)] }), {}, NOW).agents.spans).toEqual([]);
    const got = compose(state({ runs: [run(9, null, 100)] }), {}, NOW);
    expect(got.agents.spans.map((s) => [s.place, s.where])).toEqual([["p", "Agent"]]);
    expect(onCore(got)).toEqual([]);
  });

  it("lights the core for the merged result only", () => {
    const got = compose(
      state({ queue: [unit({ unit: 1, worktree: "C:/t/postgate-x" }), unit({ unit: 2, worktree: "C:/w/mine" })] }),
      {},
      NOW,
    );
    expect(got.agents.spans.map((s) => s.where).sort()).toEqual(["Master", "Other"]);
    expect(onCore(got)).toEqual(["c:1"]);
  });

  it("says nothing about an unlinked check until it is confirmed outside every tree", () => {
    const queue = [unit({ worktree: "C:/w/newborn-root" })];
    expect(compose(state({ queue, outside: new Set() }), {}, NOW).agents.spans).toEqual([]);
    expect(compose(state({ queue, outside: new Set(["c:/w/newborn-root"]) }), {}, NOW).agents.spans[0].where).toBe("Other");
  });
});
