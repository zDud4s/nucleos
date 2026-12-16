// @vitest-environment node
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import type { NodeTree, TreeJob } from "./data";
import { metroLayout, xAt } from "./metro";
import {
  BRANCH_HUE,
  branchMachine,
  buildTree,
  deadlineOf,
  ladderLine,
  ladderTicks,
  laneEvents,
  linkBlocked,
} from "./model";

const moduleUrl = import.meta.url.startsWith("file:") ? import.meta.url : `file://${import.meta.url}`;
const dir = fileURLToPath(new URL("./", moduleUrl));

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

const find = (value: TreeJob, key: string) => buildTree(value, nodes).find((n) => n.key === key)!;

describe("the living tree model", () => {
  it("has a hue for every branch state the engine declares", () => {
    const rust = readFileSync(join(dir, "../../../../core/src/tree_job/model.rs"), "utf8");
    const list = /BRANCH_STATES[^=]*=\s*&?\[([\s\S]*?)\]/.exec(rust)?.[1] ?? "";
    const states = [...list.matchAll(/"(\w+)"/g)].map((m) => m[1]);
    expect(states).toContain("gating");
    expect(states.filter((s) => !(s in BRANCH_HUE))).toEqual([]);
  });

  it("paints a node by its branch, never by the node status", () => {
    const api = find(job(), "a");
    expect(api.state).toBe("running");
    expect(api.word).toBe("gating");
  });

  it("hangs root, orchestrator and leaves, including a branch without a node", () => {
    const built = buildTree(job(), nodes);
    expect(built.map((n) => [n.key, n.parentKey])).toEqual([
      ["r", null],
      ["o", "r"],
      ["a", "o"],
      ["branch:ui", "o"],
    ]);
    const lanes = Object.fromEntries(metroLayout(built, Date.now()).map((p) => [p.node.key, p.lane]));
    expect(lanes).toEqual({ r: 0, o: 1, a: 2, "branch:ui": 3 });
  });

  it("names each wait on its own", () => {
    const branch = (state: string, extra = {}) => ({ branches: { api: { name: "api", state, node_id: "a", ...extra } } });
    const wait = (value: Partial<TreeJob>) => find(job(value), "a").wait;
    const question = { id: "d1", branch: "api", node_id: "a", question: "?" };

    expect(wait({ manifest: branch("parked"), open_decisions: [question] })).toBe("decision");
    expect(wait({ manifest: branch("parked", { park: { waits_for: ["ui"] } }) })).toBe("waits_for");
    expect(wait({ manifest: branch("queued"), waiting_after: { tree: "t0" } })).toBe("after");
    expect(wait({ manifest: branch("queued"), pending_starts: [{ name: "api", since: "", reason: "cap" }] })).toBe(
      "pending start",
    );
    expect(wait({ manifest: branch("green") })).toBe("merge queue");
    expect(find(job({ manifest: branch("merged") }), "r").wait).toBe("final verification");
    expect(find(job({ manifest: branch("merged"), state: "finished" }), "r").wait).toBeNull();
  });

  it("shows waiting on the owner as waiting, and waiting on a sibling as neutral", () => {
    const parked = { branches: { api: { name: "api", state: "parked", node_id: "a", park: { waits_for: "ui" } } } };
    expect(find(job({ manifest: parked }), "a").state).toBe("neutral");
    const question = { id: "d1", branch: "api", node_id: "a", question: "?" };
    expect(find(job({ manifest: parked, open_decisions: [question] }), "a").state).toBe("waiting");
  });

  it("counts the ladder in the daemon's words, rescue as the fifth tick", () => {
    expect(ladderLine({ fixes: 1, fix_cap: 4, rescued: false })).toBe("attempt 1/4 → fix");
    expect(ladderLine({ fixes: 4, fix_cap: 4, rescued: false })).toBe("attempt 4/4 → rescue");
    expect(ladderLine({ fixes: 4, fix_cap: 4, rescued: true })).toBe("attempt 4/4 → park");
    expect(ladderTicks({ fixes: 2, fix_cap: 4, rescued: false })).toEqual({ phases: 5, done: 2 });
    expect(ladderTicks({ fixes: 4, fix_cap: 4, rescued: true })).toEqual({ phases: 5, done: 5 });
  });

  it("gives no attempt number when the daemon sends no ladder", () => {
    expect(find(job(), "a").ladder).toBeNull();
    expect(find(job({ ladder: { api: { fixes: 1, fix_cap: 4, rescued: false } } }), "a").ladder?.fixes).toBe(1);
  });

  it("reads the ladder and the lane events from the branch facts", () => {
    const api = {
      name: "api",
      state: "fixing",
      node_id: "a",
      gates: [{ at: "2026-12-16T10:00:00Z", verdict: "red", failed_tests: ["x", "y", "z"] }],
      fix_attempts: [{ at: "2026-12-16T10:05:00Z", k: 2, cap: 4 }],
      fix_cap: 4,
      rescue: null,
    };
    const node = find(job({ manifest: { branches: { api } } }), "a");
    expect(node.ladder).toEqual({ fixes: 2, fix_cap: 4, rescued: false });
    expect(laneEvents(api).map((e) => e.label)).toEqual(["gate ✕ 3 tests", "fix 2/4"]);
    const rescued = { ...api, rescue: { at: "2026-12-16T10:09:00Z" } };
    expect(find(job({ manifest: { branches: { api: rescued } } }), "a").ladder?.rescued).toBe(true);
  });

  it("never reads the ladder out of the question text", () => {
    const park = { question: "Still red after 4 automatic fixes and a rescue run." };
    const manifest = { branches: { api: { name: "api", state: "parked", node_id: "a", park } } };
    expect(find(job({ manifest }), "a").ladder).toBeNull();
  });

  it("calls a working branch stuck after an hour without recorded progress", () => {
    const now = Date.parse("2026-12-16T12:00:00Z");
    const at = (updated_at: string) => ({
      ...nodes,
      nodes: nodes.nodes.map((n) => (n.id === "a" ? { ...n, updated_at } : n)),
    });
    const state = (updated: string) => buildTree(job(), at(updated), now).find((n) => n.key === "a")!.state;
    expect(state("2026-12-16T10:00:00Z")).toBe("stuck");
    expect(state("2026-12-16T11:50:00Z")).toBe("running");
  });

  it("takes the question deadline from the daemon's times, else draws none", () => {
    const question = { id: "d1", branch: "api", node_id: "a", question: "?" };
    const created_at = "2026-12-16T10:00:00Z";
    expect(deadlineOf(question)).toBeNull();
    expect(deadlineOf({ ...question, created_at })).toBe(Date.parse("2026-12-16T12:00:00Z"));
    expect(deadlineOf({ ...question, created_at, deadline_at: "2026-12-16T11:00:00Z" })).toBe(
      Date.parse("2026-12-16T11:00:00Z"),
    );
  });

  it("places forks at their real time on one shared map", () => {
    const now = Date.parse("2026-12-16T12:00:00Z");
    const created: Record<string, string> = {
      r: "2026-12-15T12:00:00Z",
      o: "2026-12-16T11:00:00Z",
      a: "2026-12-16T11:00:00Z",
    };
    const timed = { ...nodes, nodes: nodes.nodes.map((n) => ({ ...n, created_at: created[n.id] })) };
    const placed = metroLayout(buildTree(job(), timed, now), now);
    const forks = Object.fromEntries(placed.map((p) => [p.node.key, p.forkX]));
    expect(forks.o).toBe(xAt(Date.parse(created.o), now));
    expect(forks.a).toBe(forks.o);
    expect(forks.r).toBeLessThan(forks.o);
  });

  it("reads the merge queue, the final fix and a conflict from the manifest", () => {
    const branch = (state: string, extra = {}) => ({ branches: { api: { name: "api", state, node_id: "a", ...extra } } });
    expect(find(job({ manifest: branch("gating", { merge_request_id: 7 }) }), "a").wait).toBe("merge queue");
    const fixing = { ...branch("red"), final_fix: { state: "running" } };
    expect(find(job({ manifest: fixing }), "r").wait).toBe("final verification");
    expect(linkBlocked(find(job({ manifest: branch("gating", { conflict_request_id: 8 }) }), "a"))).toBe(true);
    expect(linkBlocked(find(job({ manifest: branch("gating") }), "a"))).toBe(false);
  });

  it("takes the branch machine from the extracted skeleton only", () => {
    const base = { root: "/x", files_read: 1 };
    const other = { table: "jobs", column: "state", states: ["running"], transitions: [] };
    const branches = { table: "manifest", column: "state", states: ["gating", "merged"], transitions: [] };
    expect(branchMachine(undefined)).toBeNull();
    expect(branchMachine({ ...base, machines: [other] })).toBeNull();
    expect(branchMachine({ ...base, machines: [other, branches] })).toBe(branches);
  });

  it("keeps the diagram prohibitions in its own sources", () => {
    const sources = readdirSync(dir)
      .filter((name) => /\.tsx?$/.test(name) && !/\.test\./.test(name))
      .map((name) => readFileSync(join(dir, name), "utf8"))
      .join("\n");
    expect(sources).not.toMatch(/gradient|drop-shadow|boxShadow|marker(End|Start)|<marker\b|<animate|@keyframes/i);
    expect(sources).not.toMatch(/strokeDasharray|#4fd1e0/i);
  });
});
