import { describe, expect, it } from "vitest";
import type { ManifestBranch, TreeDetail, WorkNode } from "./data";
import { branchHue, buildDiagram, ladderFor } from "./model";

const branch = (name: string, state: string, extra: Partial<ManifestBranch> = {}): ManifestBranch => ({
  name,
  state,
  node_id: `n-${name}`,
  ...extra,
});

function detail(branches: ManifestBranch[], extra: Partial<TreeDetail> = {}): TreeDetail {
  return {
    id: "t1",
    root_node_id: "n-root",
    project_id: "p",
    feature_branch: "spec/x",
    state: "open",
    manifest: { branches: Object.fromEntries(branches.map((b) => [b.name, b])) },
    ...extra,
  };
}

const node = (name: string, parent: string | null, kind = "leaf"): WorkNode => ({
  id: `n-${name}`,
  parent_id: parent === null ? null : `n-${parent}`,
  depth: 0,
  kind,
});

const work = [node("root", null, "orchestrator"), node("api", "root", "orchestrator"), node("db", "api")];

describe("buildDiagram", () => {
  it("takes the hierarchy from the work nodes and merges leaf to parent to feature to master", () => {
    const diagram = buildDiagram(
      detail([branch("root", "building"), branch("api", "building"), branch("db", "merged")]),
      work,
    );
    expect(diagram.links.map((link) => link.id).sort()).toEqual([
      "branch:api>branch:root",
      "branch:db>branch:api",
      "branch:root>feature",
      "feature>target",
    ]);
    const x = (id: string) => diagram.nodes.find((n) => n.id === id)!.x;
    expect(x("branch:db")).toBeLessThan(x("branch:api"));
    expect(x("feature")).toBeLessThan(x("target"));
    expect(diagram.links.find((link) => link.from === "branch:db")!.future).toBe(false);
    expect(diagram.links.find((link) => link.from === "branch:api")!.future).toBe(true);
  });

  it("paints the branch state, not the node's", () => {
    expect(branchHue("gating", false)).toBe("running");
    expect(branchHue("green", false)).toBe("done");
    expect(branchHue("red", false)).toBe("red");
    expect(branchHue("parked", true)).toBe("waiting");
    expect(branchHue("parked", false)).toBe("neutral");
    expect(branchHue("queued", false)).toBe("neutral");
    expect(branchHue("dropped", false)).toBe("cancelled");
  });

  it("names each wait reason apart, on the node it belongs to", () => {
    const base = detail(
      [
        branch("root", "building"),
        branch("api", "parked", { park: { decision_id: "d1", question: "which?" } }),
        branch("db", "parked", { park: { decision_id: "d2", waits_for: "api" } }),
        branch("ui", "green", { merge_request_id: 4 }),
      ],
      {
        waiting_after: { tree: "t0", reason: "after t0 lands" },
        pending_starts: [{ name: "cli", reason: "congestion" }],
      },
    );
    base.manifest.final_fix = { state: "running" };
    const diagram = buildDiagram(base, []);
    const waits = (id: string) => diagram.nodes.find((n) => n.id === id)!.waits.map((w) => w.kind);
    expect(waits("branch:api")).toEqual(["decision"]);
    expect(waits("branch:db")).toEqual(["waits_for"]);
    expect(waits("branch:ui")).toEqual(["merge_queue"]);
    expect(waits("branch:root")).toEqual(["after"]);
    expect(waits("branch:cli")).toEqual(["pending_start"]);
    expect(waits("feature")).toEqual(["final_verification"]);
    expect(diagram.nodes.find((n) => n.id === "branch:cli")!.future).toBe(true);
  });

  it("ends in held when the landing is held, and omits a dropped branch's link", () => {
    const base = detail([branch("api", "dropped")]);
    base.manifest.landing = "held";
    const diagram = buildDiagram(base, []);
    expect(diagram.nodes.find((n) => n.id === "target")!.name).toBe("held");
    expect(diagram.links.map((link) => link.id)).toEqual(["feature>target"]);
  });

  it("still draws a manifest whose parents loop", () => {
    const diagram = buildDiagram(
      detail([branch("a", "building", { parent: "b" }), branch("b", "building", { parent: "a" })]),
      [],
    );
    expect(diagram.nodes).toHaveLength(4);
  });
});

describe("ladderFor", () => {
  it("never invents the attempt count", () => {
    expect(ladderFor("red", null)).toEqual({ text: "attempt ?/4 → fix run or rescue", ticks: null });
    expect(ladderFor("building", null)).toBeNull();
    expect(
      ladderFor("parked", "The gate of branch api failed after 4 automatic fixes and a rescue run; last findings:"),
    ).toEqual({ text: "attempt 4/4 and the rescue → your answer", ticks: 5 });
  });
});
