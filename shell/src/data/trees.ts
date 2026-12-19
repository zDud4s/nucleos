import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch, apiText } from "./client";
import { keys } from "./keys";

/**
 * The trees and the briefing: the daemon's journal, read as structured data.
 *
 * The daemon sends facts (counts, durations, titles); the sentences the owner reads are composed
 * here, in English, by the `compose*` functions below.
 */

/** What an entry in a branch's journal is. */
export type JournalKind = "tried" | "failed" | "decided" | "note" | "close";

export interface JournalEntry {
  id: number;
  tree_job_id: string;
  branch: string;
  node_id: string | null;
  seq: number;
  at: string;
  kind: string;
  author: string;
  text: string;
  payload: unknown;
}

export interface TreeWaiting {
  since: string;
  wait_secs: number;
  /** The daemon's short rendering of `wait_secs`, e.g. `17h`. */
  wait_human: string;
  why: string;
  decision_id: string;
  branch: string | null;
  what_to_do: string;
}

export interface TreeGate {
  status?: string;
  name?: string;
  [key: string]: unknown;
}

export interface TreeBranch {
  name: string;
  state: string | null;
  node_id: string | null;
  /** The three owner sentences: null until the node closes. */
  purpose: string | null;
  what_it_did: string | null;
  what_changes_for_you: string | null;
  journal: JournalEntry[];
  gates: TreeGate[];
}

export interface TreeCost {
  runs: number;
  usd: number;
  unmeasured_runs: number;
}

export interface Tree {
  id: string;
  /** The human title, or the id with a shortened goal for a tree that never had one. */
  title: string;
  has_title: boolean;
  purpose: string | null;
  state: string;
  created_at: string;
  waiting: TreeWaiting | null;
  cost: TreeCost;
  branches: TreeBranch[];
}

/* ------------------------------------------------------------ briefing -- */

export interface BriefingTreeLine {
  tree_id: string;
  title: string;
  has_title: boolean;
  at: string;
  sentence?: string;
}

export interface BriefingFailedLine extends BriefingTreeLine {
  status?: string;
  reason?: string;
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
  open_decisions?: number;
  sentence?: string;
}

export interface Briefing {
  window: { from: string; to: string; defaulted: boolean };
  counts: {
    finished: number;
    merge_ready: number;
    waiting: number;
    failed: number;
    brakes: number;
    runs: number;
  };
  finished: BriefingTreeLine[];
  merge_ready: BriefingTreeLine[];
  failed: BriefingFailedLine[];
  waiting: BriefingWaitLine[];
  brakes: {
    plan_limit: number;
    breaker: number;
    hourly_cap: number;
    daily_cap: number;
    other: number;
    total: number;
  };
  spend: {
    usd: number;
    runs: number;
    unmeasured_runs: number;
    by_origin?: { origin: string; runs: number; usd: number; unmeasured_runs: number }[];
  };
}

export interface BriefingSnapshot {
  snapshot_id: number;
  /** Present on a reopened snapshot only. */
  created_at?: string;
  briefing: Briefing;
}

/** Opening the briefing stores a snapshot, so it is read once per visit. */
export function useBriefing(enabled = true) {
  return useQuery({
    queryKey: keys.trees.briefing,
    queryFn: () => apiFetch<BriefingSnapshot>("/journal/briefing"),
    enabled,
  });
}

/** A stored snapshot, as it was shown. `id` is `null` while none is chosen. */
export function useBriefingSnapshot(id: number | null) {
  return useQuery({
    queryKey: keys.trees.snapshot(id ?? -1),
    queryFn: () => apiFetch<BriefingSnapshot>(`/journal/briefing/${id}`),
    enabled: id !== null,
  });
}

/** Ends a tree. The daemon refuses with 409 while branches are live, unless `force`. */
export function useAbandonTree() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, reason, force }: { id: string; reason: string; force: boolean }) =>
      apiFetch<{ id: string; state: string }>(`/trees/${encodeURIComponent(id)}/abandon`, {
        method: "POST",
        body: JSON.stringify({ reason, force }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.trees.all });
      void queryClient.invalidateQueries({ queryKey: ["tree-diagram"] });
    },
  });
}

/** A tree waiting for a slot to start: it says so, or every branch is still queued. Never a running one. */
export function isQueuedTree(tree: Tree): boolean {
  if (tree.state === "queued") return true;
  return tree.state !== "running" && tree.branches.length > 0 && tree.branches.every((b) => b.state === "queued");
}

/** Puts a queued tree first in the start queue. */
export function moveTreeToFront(id: string): Promise<unknown> {
  return apiFetch(`/trees/${encodeURIComponent(id)}/queue_move`, {
    method: "POST",
    body: JSON.stringify({ to: "front" }),
  });
}

/** `moveTreeToFront` as a mutation: the trees refresh after it succeeds. */
export function useMoveTreeToFront() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: moveTreeToFront,
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.trees.all });
    },
  });
}

/** Mark the briefing as seen: the global last visit moves to the snapshot's window end. */
export function useMarkSeen() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (snapshotId: number) =>
      apiFetch<{ moved: boolean; last_visit: string | null }>("/journal/seen", {
        method: "POST",
        body: JSON.stringify({ snapshot_id: snapshotId }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.trees.briefing });
    },
  });
}

/** The branch against its feature branch, as `git diff` printed it. */
export function useBranchDiff(treeId: string, branch: string, enabled: boolean) {
  return useQuery({
    queryKey: keys.trees.diff(treeId, branch),
    queryFn: () =>
      apiText(`/trees/${encodeURIComponent(treeId)}/diff?branch=${encodeURIComponent(branch)}`),
    enabled,
    retry: false,
  });
}

/* ---------------------------------------------------------- composition -- */

function plural(n: number, one: string, many: string): string {
  return `${n} ${n === 1 ? one : many}`;
}

/** `$1.23`, or `$0.00` for nothing measured. */
export function formatUsd(usd: number): string {
  return `$${usd.toFixed(2)}`;
}

/** A tree's cost line: `3 runs · $1.20`, with the runs the daemon could not price counted apart. */
export function composeCost(cost: TreeCost): string {
  const base = `${plural(cost.runs, "run", "runs")} · ${formatUsd(cost.usd)}`;
  return cost.unmeasured_runs > 0 ? `${base} · ${cost.unmeasured_runs} unmeasured` : base;
}

/** The headline sentence for a waiting tree: who is waited on and for how long. */
export function composeWaiting(title: string, waitHuman: string): string {
  return `${title} has been waiting for you for ${waitHuman}`;
}

/** The sentences of a briefing, in reading order. Empty parts are left out. */
export function composeBriefing(briefing: Briefing): string[] {
  const { counts, brakes, spend } = briefing;
  const lines: string[] = [];
  if (counts.finished > 0) lines.push(`${plural(counts.finished, "tree", "trees")} finished`);
  if (counts.merge_ready > 0) lines.push(`${counts.merge_ready} ready to merge`);
  if (counts.failed > 0) lines.push(`${counts.failed} failed`);
  if (counts.waiting > 0) lines.push(`${counts.waiting} waiting for you`);
  if (brakes.total > 0) lines.push(composeBrakes(brakes));
  lines.push(
    spend.runs === 0
      ? "No runs in this window"
      : `${plural(spend.runs, "run", "runs")} · ${formatUsd(spend.usd)}` +
          (spend.unmeasured_runs > 0 ? ` · ${spend.unmeasured_runs} unmeasured` : ""),
  );
  return lines;
}

/** `3 brakes: 2 plan limit, 1 breaker` — only the causes that fired. */
export function composeBrakes(brakes: Briefing["brakes"]): string {
  const parts: [number, string][] = [
    [brakes.plan_limit, "plan limit"],
    [brakes.breaker, "breaker"],
    [brakes.hourly_cap, "hourly cap"],
    [brakes.daily_cap, "daily cap"],
    [brakes.other, "other"],
  ];
  const causes = parts.filter(([n]) => n > 0).map(([n, label]) => `${n} ${label}`);
  const head = plural(brakes.total, "brake", "brakes");
  return causes.length === 0 ? head : `${head}: ${causes.join(", ")}`;
}

/** The label of a briefing's window: `since <from>`, or `last 24 hours` when the daemon defaulted it. */
export function composeWindow(window: Briefing["window"]): string {
  return window.defaulted ? "Last 24 hours" : `Since ${new Date(window.from).toLocaleString("en-GB")}`;
}
