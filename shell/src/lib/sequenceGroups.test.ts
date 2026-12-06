// @vitest-environment node
import { describe, expect, it } from "vitest";
import type { FeedEntry } from "../data/feed";
import { buildSequences, sequenceGravityCounts, treeKeyOf } from "./sequences";

const MINUTE = 60_000;
const T0 = Date.UTC(2026, 8, 16, 21, 0);

function line(id: number, minute: number, kind: string, summary: string, overrides: Partial<FeedEntry> = {}): FeedEntry {
  return {
    id,
    project_id: "alpha",
    kind,
    summary,
    run_id: null,
    subject: null,
    created_at: new Date(T0 + minute * MINUTE).toISOString(),
    ...overrides,
  };
}

describe("a tree's lines are one row", () => {
  it("reads the tree out of the summary shapes the nucleo writes", () => {
    expect(treeKeyOf(line(1, 0, "work_tree_stalled", "Fix login: the tree has not moved for 20 minutes"))).toBe("goal:Fix login");
    expect(treeKeyOf(line(2, 0, "tree_needs_owner", "tree t-9 is waiting for you: pick one"))).toBe("t-9");
    expect(treeKeyOf(line(3, 0, "work_tree_root_start_failed", "tree job t-9 is open but its root run did not start: x"))).toBe("t-9");
    expect(treeKeyOf(line(4, 0, "session_wake_failed", "could not wake session s1 about tree t-9: gone"))).toBe("t-9");
    expect(treeKeyOf(line(5, 0, "job_started", "Fix login: started"))).toBeNull();
  });

  it("collapses repeated parks, stalls and wakes of one tree into one row with a count", () => {
    const lines = [
      ...Array.from({ length: 5 }, (_, i) => line(10 + i, i * 10, "work_tree_parked", "Fix login: blocked — root, decision d1 — precisa de: x")),
      line(20, 60, "work_tree_stalled", "Fix login: the tree has not moved for 20 minutes"),
      line(21, 70, "session_wake_failed", "could not wake session s1 about tree t-9: gone"),
    ];
    const rows = buildSequences(lines);
    const login = rows.find((row) => row.name === "Fix login");
    expect(login?.family).toBe("tree");
    expect(login?.lines).toHaveLength(6);
    expect(login?.repeat).toBe(6);
    expect(login?.says).toBe("node tree stalled");
    expect(rows.find((row) => row.name === "tree t-9")?.repeat).toBeNull();
    expect(rows).toHaveLength(2);
  });

  it("keeps different trees apart", () => {
    const rows = buildSequences([
      line(1, 0, "work_tree_stalled", "A: the tree has not moved"),
      line(2, 1, "work_tree_stalled", "B: the tree has not moved"),
    ]);
    expect(rows.map((row) => row.name).sort()).toEqual(["A", "B"]);
  });
});

describe("failed runs of one project ending the same way are one row", () => {
  const run = (id: number, minute: number, runId: number, project = "alpha") =>
    line(id, minute, "worktree_gate_failed", "worktree gate failed", { run_id: runId, project_id: project, subject: `run:${runId}` });

  it("merges them with a count and leaves a lone run alone", () => {
    const rows = buildSequences([run(1, 0, 11), run(2, 5, 12), run(3, 9, 13), run(4, 10, 14, "beta")]);
    const merged = rows.find((row) => row.family === "runs");
    expect(merged?.repeat).toBe(3);
    expect(merged?.owner).toBe("alpha");
    expect(rows.find((row) => row.key === "run:14")?.repeat).toBeNull();
    expect(rows).toHaveLength(2);
  });

  it("never merges routine runs", () => {
    const rows = buildSequences([
      line(1, 0, "worktree_run_completed", "done", { run_id: 1, subject: "run:1" }),
      line(2, 1, "worktree_run_completed", "done", { run_id: 2, subject: "run:2" }),
    ]);
    expect(rows).toHaveLength(2);
  });
});

describe("the headline counts items, not events", () => {
  it("counts a tree once however often it repeats", () => {
    const lines = [
      ...Array.from({ length: 37 }, (_, i) => line(i + 1, i, "work_tree_stalled", "Fix login: stuck")),
      line(100, 50, "work_tree_stalled", "Other: stuck"),
      ...[1, 2, 3].map((n) => line(200 + n, 60 + n, "worktree_gate_failed", "worktree gate failed", { run_id: n, subject: `run:${n}` })),
    ];
    const counts = sequenceGravityCounts(buildSequences(lines));
    expect(counts.wrong + counts.held + counts.asks + counts.routine).toBe(3);
  });
});
