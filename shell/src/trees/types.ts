/**
 * Shapes of the trees overview and the briefing, read off `core/src/tree_overview/mod.rs` and
 * `core/src/tree_journal/{briefing,http}.rs`. The daemon sends data; `compose.ts` makes the words.
 */

export type JournalKind =
  | "tried" | "failed" | "decided" | "note" | "close" | "launched" | "branch_started"
  | "run_opened" | "run_closed" | "gate" | "park" | "unpark" | "decision_asked"
  | "decision_answered" | "widen_paths" | "brake" | "merge" | "abandon";

export interface JournalEntry {
  id: number;
  tree_job_id: string;
  branch: string;
  node_id: string | null;
  seq: number;
  at: string;
  kind: JournalKind | string;
  author: string;
  text: string;
  payload: unknown;
}

export interface TreeCost {
  runs: number;
  usd: number;
  unmeasured_runs: number;
}

export interface TreeWaiting {
  decision_id: string;
  since: string;
  wait_secs: number;
  wait_human: string;
  question: string;
  is_widen_request: boolean;
  branch: string | null;
  node_id: string | null;
}

export interface GateSummary {
  total: number;
  green: number;
  last_status: string | null;
  last_at: string | null;
  last_failure: string | null;
}

export interface BranchOverview {
  name: string;
  state: string | null;
  node_id: string | null;
  purpose: string | null;
  what_it_did: string | null;
  what_changes_for_you: string | null;
  gates: GateSummary;
  timeline: JournalEntry[];
}

export interface TreeOverview {
  id: string;
  title: string;
  title_is_fallback: boolean;
  purpose: string | null;
  state: string;
  created_at: string;
  cost: TreeCost;
  waiting_on_owner: boolean;
  waiting: TreeWaiting[];
  branches: BranchOverview[];
  timeline: JournalEntry[];
}

export interface TreesOverview {
  trees: TreeOverview[];
}

export interface BriefingTreeLine {
  tree_id: string;
  title: string;
  has_title: boolean;
  at: string;
  sentence: string;
}

export interface BriefingFailedLine extends BriefingTreeLine {
  status: string;
  reason: string;
}

export interface BriefingWaitLine {
  tree_id: string;
  title: string;
  has_title: boolean;
  decision_id: string;
  branch: string | null;
  since: string;
  wait_secs: number;
  wait_human: string;
  question: string;
  open_decisions: number;
  sentence: string;
}

export interface Briefing {
  window: { from: string; to: string; defaulted: boolean };
  counts: { finished: number; merge_ready: number; waiting: number; failed: number; brakes: number; runs: number };
  finished: BriefingTreeLine[];
  merge_ready: BriefingTreeLine[];
  failed: BriefingFailedLine[];
  waiting: BriefingWaitLine[];
  brakes: { plan_limit: number; breaker: number; hourly_cap: number; daily_cap: number; other: number; total: number };
  spend: {
    usd: number;
    runs: number;
    unmeasured_runs: number;
    by_origin: { origin: string; runs: number; usd: number; unmeasured_runs: number }[];
  };
}

export interface BriefingReply {
  snapshot_id: number;
  created_at?: string;
  briefing: Briefing;
}

export interface BranchJournal {
  tree_id: string;
  branch: string | null;
  entries: JournalEntry[];
}
