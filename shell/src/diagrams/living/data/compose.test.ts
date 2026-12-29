import { describe, expect, it } from "vitest";
import type { FleetNode } from "../../../fleet/types";
import { compose as composeRing } from "../../ring/data/compose";
import { iso, journal, NOW, run, state, unit } from "../../ring/data/fixtures";
import { NOW_MARK } from "../types";
import { compose, firstLook, type Picture } from "./compose";
import type { LivingRunRow } from "./raw";

const row = (id: number, over: Partial<LivingRunRow> = {}): LivingRunRow => ({
  id,
  status: "running",
  project_id: "lantern",
  created_at: iso(120),
  completed_at: null,
  prompt_excerpt: "Paint the lighthouse",
  ...over,
});

const node = (id: string, over: Partial<FleetNode> = {}): FleetNode => ({
  id,
  parent_id: null,
  root_id: id,
  depth: 0,
  harness: "x",
  model: null,
  role: null,
  label: "",
  state: "busy",
  started_at: iso(300),
  ended_at: null,
  pinned: false,
  done_omitted: 0,
  project: null,
  run_id: null,
  capabilities: { stop: false, open_run: false, full_transcript: false, pin: false },
  ...over,
});

const picture = (over: Partial<Picture> = {}): Picture => ({
  ring: composeRing(
    state({ queue: [unit()], runs: [run(9, { kind: "tree", tree_id: "alpha", node_id: "n-parser" })] }),
    {},
    NOW,
  ),
  rows: [row(9, { tree_job_id: "alpha" }), row(10)],
  journal: [],
  projects: ["lantern"],
  fleet: [],
  projectOf: () => "lantern",
  name: (r) => `run ${r.id}`,
  now: NOW,
  ...over,
});

describe("living compose", () => {
  it("puts a tree's agents and checks on their branch and the rest at the top", () => {
    const got = compose(picture());
    const [project] = got.projects;
    const [t] = project.trees;
    const [branch] = t.branches;
    expect(branch.node).toBe("b:alpha/parser");
    expect(branch.runs.map((r) => [r.id, r.kind, r.since])).toEqual([
      ["c:1", "test", NOW - 60],
      ["r:9", "agent", NOW - 120],
    ]);
    expect(got.top.map((x) => [x.id, x.kind, x.project])).toEqual([["r:10", "agent", "lantern"]]);
  });

  it("never guesses the project of a tree", () => {
    const got = compose(picture({ projectOf: () => null }));
    expect(got.projects[0].trees).toEqual([]);
    expect(got.top.map((x) => x.id)).toEqual(["r:9", "r:10"]);
  });

  it("keeps the now mark in the history", () => {
    const [t] = compose(picture()).projects[0].history.trees;
    const parser = t.kids.find((k) => k.key === "parser")!;
    expect(parser.t1).toBe(NOW_MARK);
    expect(parser.segs[parser.segs.length - 1][1]).toBe(NOW_MARK);
  });

  it("lists sessions with their busy subagents and counts the idle ones", () => {
    const got = compose(
      picture({
        fleet: [
          node("a", { label: "Harbour", project: "nowhere" }),
          node("a1", { root_id: "a", depth: 1, role: "scout" }),
          node("a2", { root_id: "a", depth: 1, state: "done" }),
          node("b", { state: "idle" }),
          node("c", { run_id: 9 }),
        ],
      }),
    );
    const found = got.top.filter((x) => x.kind === "session");
    expect(found.map((x) => [x.id, x.name, x.project, x.subs.map((s) => s.name)])).toEqual([["s:a", "Harbour", null, ["scout"]]]);
    expect(got.idleSessions).toBe(1);
  });

  it("shows checks of master under the home project and unlinked ones under none", () => {
    const ring = composeRing(
      state({ queue: [unit({ unit: 1, worktree: "C:/t/postgate-x" }), unit({ unit: 2, worktree: "C:/w/mine" })] }),
      {},
      NOW,
    );
    const got = compose(picture({ ring, rows: [] }));
    expect(got.top.map((x) => [x.kind, x.name, x.project])).toEqual([
      ["master", "Testing master (core)", "nucleos"],
      ["test", "Testing an unlinked worktree (core)", null],
    ]);
    expect(got.projects.map((p) => p.name)).toEqual(["lantern", "NucleOS"]);
  });

  it("keeps recent agents and finished trees in a project's history", () => {
    const merged = { ...journal("old", { state: "merged", journal: [{ at: iso(900), kind: "merge" }] }), state: "finished", title: "old - Rig the mast", created_at: iso(5000) };
    const got = compose(
      picture({
        rows: [row(1, { status: "completed", completed_at: iso(100) }), row(2, { status: "completed", completed_at: iso(200_000) })],
        journal: [merged],
        ring: composeRing(state({ journal: [], trees: {} }), {}, NOW),
      }),
    );
    const { history } = got.projects[0];
    expect(history.agents.map((a) => [a.id, a.status])).toEqual([["r:1", "completed"]]);
    expect(history.done.map((d) => [d.name, d.merged, d.until])).toEqual([["Rig the mast", 1, NOW - 900]]);
    expect(history.done[0].branches.map((b) => [b.name, b.at.length])).toEqual([["Main line", 0], ["parser", 1]]);
  });

  it("draws projects and loose agents before the trees are read", () => {
    const got = firstLook([row(9, { tree_job_id: "alpha" }), row(10)], ["lantern"], (r) => `run ${r.id}`);
    expect(got.top.map((x) => x.id)).toEqual(["r:10"]);
    expect(got.projects.map((p) => [p.key, p.trees.length])).toEqual([["lantern", 0]]);
  });

});
