// §spec editor-visual-de-workflows
import { describe, expect, it } from "vitest";
import {
  addNode,
  changedBodies,
  commit,
  connect,
  isDirty,
  markSaved,
  patchEdge,
  patchNode,
  redo,
  removeEdges,
  removeNodes,
  renameNode,
  setBody,
  startHistory,
  toView,
  toViewEdges,
  undo,
  type Draft,
} from "./workflow-draft";

function base(): Draft {
  return {
    graph: {
      nodes: [
        { id: "a", type: "agent", body: "nodes/a.md" },
        { id: "b", type: "command", command: "ls" },
        { id: "f", type: "fan", source: "a", each: ["a", "b"] },
      ],
      edges: [
        { from: "a", to: "b" },
        { from: "b", to: "f", verdict: "pass" },
      ],
    },
    bodies: { "nodes/a.md": "hello" },
    renames: {},
  };
}

describe("history", () => {
  it("commits, undoes, redoes and clears the future on a new commit", () => {
    const d0 = base();
    let h = startHistory(d0);
    const d1 = setBody(d0, "nodes/a.md", "x");
    h = commit(h, d1);
    expect(isDirty(h)).toBe(true);
    h = undo(h);
    expect(h.present).toBe(d0);
    expect(isDirty(h)).toBe(false);
    h = redo(h);
    expect(h.present).toBe(d1);
    h = undo(h);
    h = commit(h, setBody(d0, "nodes/a.md", "y"));
    expect(h.future).toHaveLength(0);
  });

  it("markSaved resets dirtiness and renames", () => {
    let h = startHistory(base());
    const r = renameNode(h.present, "a", "z");
    if ("error" in r) throw new Error(r.error);
    h = commit(h, r.draft);
    expect(isDirty(h)).toBe(true);
    h = markSaved(h);
    expect(isDirty(h)).toBe(false);
    expect(h.present.renames).toEqual({});
  });
});

describe("addNode", () => {
  it("picks the smallest unused id and gives an agent a body file", () => {
    const { draft, id } = addNode(base(), "agent", "b");
    expect(id).toBe("agent-1");
    expect(draft.graph.nodes.find((n) => n.id === id)?.body).toBe("nodes/agent-1.md");
    expect(draft.bodies["nodes/agent-1.md"]).toBe("");
    expect(draft.graph.edges[draft.graph.edges.length - 1]).toEqual({ from: "b", to: "agent-1" });
    expect(addNode(draft, "agent").id).toBe("agent-2");
  });
});

describe("removal", () => {
  it("drops touching edges and cleans fan references", () => {
    const d = removeNodes(base(), ["a"]);
    expect(d.graph.edges).toEqual([{ from: "b", to: "f", verdict: "pass" }]);
    const fan = d.graph.nodes.find((n) => n.id === "f");
    expect(fan?.each).toEqual(["b"]);
    expect(fan?.source).toBeUndefined();
  });

  it("removes edges by index", () => {
    expect(removeEdges(base(), [0]).graph.edges).toHaveLength(1);
  });
});

describe("connect", () => {
  it("ignores self, duplicates and unknown ids", () => {
    const d = base();
    expect(connect(d, "a", "a")).toBe(d);
    expect(connect(d, "a", "b")).toBe(d);
    expect(connect(d, "a", "nope")).toBe(d);
    expect(connect(d, "a", "f").graph.edges).toHaveLength(3);
  });
});

describe("patches", () => {
  it("removes keys on empty values and keeps typed ones", () => {
    let d = patchNode(base(), "b", { command: "", timeout: "5m" });
    expect(d.graph.nodes[1]).toEqual({ id: "b", type: "command", timeout: "5m" });
    d = patchNode(d, "f", { each: [], concurrency: 3 });
    expect(d.graph.nodes[2]?.each).toBeUndefined();
    expect(d.graph.nodes[2]?.concurrency).toBe(3);
  });

  it("keeps when and verdict exclusive", () => {
    let d = patchEdge(base(), 1, { when: "ok" });
    expect(d.graph.edges[1]).toEqual({ from: "b", to: "f", when: "ok" });
    d = patchEdge(d, 1, { verdict: "fail" });
    expect(d.graph.edges[1]).toEqual({ from: "b", to: "f", verdict: "fail" });
    d = patchEdge(d, 1, { when: undefined, verdict: undefined });
    expect(d.graph.edges[1]).toEqual({ from: "b", to: "f" });
  });
});

describe("renameNode", () => {
  it("rewrites references, records renames and collapses chains", () => {
    const first = renameNode(base(), "a", "x");
    if ("error" in first) throw new Error(first.error);
    const second = renameNode(first.draft, "x", "y");
    if ("error" in second) throw new Error(second.error);
    expect(second.draft.renames).toEqual({ a: "y" });
    const fan = second.draft.graph.nodes.find((n) => n.id === "f");
    expect(fan?.source).toBe("y");
    expect(fan?.each).toEqual(["y", "b"]);
    expect(second.draft.graph.edges[0]).toEqual({ from: "y", to: "b" });
    expect(second.draft.graph.nodes[0]?.body).toBe("nodes/a.md");
  });

  it("refuses empty, spaced and clashing names", () => {
    expect(renameNode(base(), "a", "  ")).toHaveProperty("error");
    expect(renameNode(base(), "a", "x y")).toHaveProperty("error");
    expect(renameNode(base(), "a", "b")).toHaveProperty("error");
  });

  it("drops a renaming back to the original out of the map", () => {
    const first = renameNode(base(), "a", "x");
    if ("error" in first) throw new Error(first.error);
    const back = renameNode(first.draft, "x", "a");
    if ("error" in back) throw new Error(back.error);
    expect(back.draft.renames).toEqual({});
  });
});

describe("changedBodies", () => {
  it("returns only referenced bodies that differ from what was loaded", () => {
    const loaded = { "nodes/a.md": "hello", "nodes/gone.md": "old" };
    expect(changedBodies(base(), loaded)).toEqual({});
    const edited = setBody(base(), "nodes/a.md", "changed");
    expect(changedBodies(edited, loaded)).toEqual({ "nodes/a.md": "changed" });
    const added = addNode(base(), "agent").draft;
    expect(changedBodies(added, loaded)).toEqual({ "nodes/agent-1.md": "" });
    const orphan = setBody(base(), "nodes/orphan.md", "zzz");
    expect(changedBodies(orphan, loaded)).toEqual({});
  });
});

describe("view adapters", () => {
  it("defaults the label and marks verdict sources as gates", () => {
    const view = toView(base().graph);
    expect(view[0]).toMatchObject({ id: "a", label: "a", role: "plain", fields: [] });
    expect(view[1]?.role).toBe("gate");
    expect(toViewEdges(base().graph)[1]).toEqual({ from: "b", to: "f", verdict: "pass" });
  });
});
