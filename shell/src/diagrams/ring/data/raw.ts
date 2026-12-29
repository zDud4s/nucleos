/** The daemon answers the feed is composed from: only the fields that are read. */

export interface RawUnit {
  unit: number | string;
  origin?: string | null;
  origin_id?: number | string | null;
  status: string;
  kind?: string | null;
  group?: string | null;
  worktree?: string | null;
  started_at?: string | null;
  finished_at?: string | null;
}

export interface RawTicket {
  ticket: number | string;
}

export interface RawBranch {
  state: string;
  base?: string | null;
  node_id?: string | null;
  worktree?: string | null;
  gate_ticket?: RawTicket | null;
  gate_check_ticket?: RawTicket | null;
  gate_recheck_ticket?: RawTicket | null;
  merged_at?: string | null;
  dropped_at?: string | null;
  slot_reserved_at?: string | null;
}

/** `GET /trees/{id}`. */
export interface RawTree {
  state?: string;
  project_id?: string | null;
  title?: string | null;
  goal?: string | null;
  purpose?: string | null;
  created_at: string;
  root_node_id?: string | null;
  feature_branch?: string | null;
  waiting_after?: { tree?: string | null } | null;
  manifest: { branches: Record<string, RawBranch> };
}

export interface RawJournalEntry {
  at: string;
  kind: string;
  payload?: { run_id?: unknown } | null;
}

export interface RawJournalBranch {
  name: string;
  state?: string;
  journal: RawJournalEntry[];
  gates: { at: string; verdict: string }[];
}

/** One row of `GET /journal/trees`. */
export interface RawJournalTree {
  id: string;
  state?: string;
  title?: string | null;
  created_at?: string | null;
  waiting?: unknown;
  branches: RawJournalBranch[];
}

/** The slice of `GET /runs/{id}` kept after reading it. */
export interface RawRun {
  id: number | string;
  status?: string;
  part_of?: { kind: string; tree_id?: string | null; node_id?: string | null } | null;
  lineage?: { id: number | string; started_at?: string | null }[] | null;
}

/** Everything one picture is made of. */
export interface RawState {
  journal: RawJournalTree[];
  queue: RawUnit[];
  /** Open trees by id. */
  trees: Record<string, RawTree>;
  /** Running agent runs. */
  runs: RawRun[];
  /**
   * Worktrees (plain paths) confirmed to belong to no tree. Absent when the input is one complete
   * snapshot, where an unlinked worktree is outside every tree by definition.
   */
  outside?: ReadonlySet<string>;
  /** Trees whose check history or running agents are not all read yet. Absent for one complete snapshot. */
  partial?: ReadonlySet<string>;
}

/** Finished and live checks by plain worktree path. */
export type RawHistory = Record<string, RawUnit[]>;
