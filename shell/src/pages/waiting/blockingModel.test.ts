import { describe, expect, it } from "vitest";

import { buildRows, dedupeMerges, place, type OverviewTree, type WaitingItem } from "./blockingModel";

const item = (over: Partial<WaitingItem> & Pick<WaitingItem, "family" | "id">): WaitingItem => ({
  title: over.id,
  blocks: "nothing",
  since: "2026-12-14T10:00:00Z",
  project_id: null,
  chat_id: null,
  run_id: null,
  tree_id: null,
  node_id: null,
  decision_ids: [],
  ...over,
});

const tree = (id: string, decisions: string[] = []): OverviewTree => ({
  id,
  title: `tree ${id}`,
  state: "open",
  waiting: decisions.map((decision_id) => ({ decision_id, node_id: "n1", branch: "feature/x" })),
});

describe("dedupeMerges", () => {
  it("folds the land-owner decision into its merge", () => {
    const rows = dedupeMerges([
      item({ family: "vcs_owner_merges", id: "7", blocks: "merge" }),
      item({ family: "tree_decisions", id: "land-owner-7-abc", blocks: "tree", tree_id: "t1" }),
      item({ family: "tree_decisions", id: "land-owner-70-abc" }),
    ]);
    expect(rows.map((r) => r.id)).toEqual(["7", "land-owner-70-abc"]);
    expect(rows[0]).toMatchObject({ tree_id: "t1", decision_ids: ["land-owner-7-abc"] });
  });
});

describe("buildRows", () => {
  it("orders by how much an answer unblocks, then by the longest wait", () => {
    const rows = buildRows(
      [
        item({ family: "asks", id: "a", blocks: "chat", since: "2026-12-14T09:00:00Z" }),
        item({ family: "proposals", id: "1", blocks: "nothing" }),
        item({ family: "runs_awaiting_approval", id: "2", blocks: "run", run_id: 2, since: "2026-12-14T08:00:00Z" }),
        item({ family: "tree_decisions", id: "d", blocks: "tree", tree_id: "t1" }),
      ],
      [tree("t1"), tree("t2"), tree("t3")],
      [
        { tree: "t2", after: "t1" },
        { tree: "t3", after: "t2" },
      ],
    );
    expect(rows.map((r) => r.item.id)).toEqual(["d", "2", "a", "1"]);
    expect(rows[0]!.blocked.map((b) => [b.kind, b.depth, b.label])).toEqual([
      ["tree", 1, "tree waiting"],
      ["after", 2, "tree t2"],
      ["after", 3, "tree t3"],
    ]);
    expect(rows[1]!.blocked[0]!.label).toBe("run #2 · slot held");
  });

  it("finds a merge's tree through its decision, and survives an after cycle", () => {
    const [row] = buildRows(
      [item({ family: "vcs_owner_merges", id: "7", blocks: "merge", decision_ids: ["land-owner-7-abc"] })],
      [tree("t1", ["land-owner-7-abc"]), tree("t2")],
      [
        { tree: "t2", after: "t1" },
        { tree: "t1", after: "t2" },
      ],
    );
    expect(row!.blocked.map((b) => b.label)).toEqual(["merge waiting", "tree t2"]);
  });
});

describe("place", () => {
  it("puts order on x and parallel trees on their own lanes", () => {
    const rows = buildRows(
      [item({ family: "tree_decisions", id: "d", blocks: "branch", tree_id: "t1", node_id: "n1" })],
      [tree("t1", ["d"])],
      [
        { tree: "t2", after: "t1" },
        { tree: "t3", after: "t1" },
      ],
    );
    const { nodes, lanes, cols } = place(rows);
    expect(nodes.map((n) => [n.col, n.lane])).toEqual([
      [0, 0],
      [1, 0],
      [2, 0],
      [2, 1],
    ]);
    expect([lanes, cols]).toEqual([2, 3]);
  });
});
