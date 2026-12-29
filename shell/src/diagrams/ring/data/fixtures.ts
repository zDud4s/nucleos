/** Small invented inputs for the tests of this folder. */
import type { RawJournalTree, RawRun, RawState, RawTree, RawUnit } from "./raw";

export const NOW = 1_800_000_000.5;
export const iso = (ago: number) => new Date(Math.round((NOW - ago) * 1000)).toISOString();

export const tree = (over: Partial<RawTree> = {}): RawTree => ({
  title: "Tidy the gate",
  created_at: iso(5000),
  root_node_id: "n-root",
  manifest: {
    branches: {
      root: { state: "building", node_id: "n-root", worktree: "C:/w/alpha-root" },
      parser: { state: "building", base: "root", node_id: "n-parser", worktree: "C:/w/alpha-parser", gate_ticket: { ticket: 7 } },
    },
  },
  ...over,
});

export const journal = (id: string, parser: Partial<RawJournalTree["branches"][number]> = {}): RawJournalTree => ({
  id,
  state: "open",
  branches: [
    { name: "root", journal: [{ at: iso(4000), kind: "branch_started" }], gates: [] },
    { name: "parser", journal: [{ at: iso(3000), kind: "branch_started" }], gates: [], ...parser },
  ],
});

export const unit = (over: Partial<RawUnit> = {}): RawUnit => ({
  unit: 1,
  status: "running",
  kind: "test",
  group: "core",
  worktree: "\\\\?\\C:\\w\\alpha-parser",
  started_at: iso(60),
  ...over,
});

export const run = (id: number, part: RawRun["part_of"], ago = 120): RawRun => ({
  id,
  status: "running",
  part_of: part,
  lineage: [{ id, started_at: iso(ago) }],
});

export const state = (over: Partial<RawState> = {}): RawState => ({
  journal: [journal("alpha")],
  queue: [],
  trees: { alpha: tree() },
  runs: [],
  ...over,
});
