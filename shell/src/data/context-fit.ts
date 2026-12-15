import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "./client";
import type { AnalyticsDays } from "./analytics";
import { keys } from "./keys";

/**
 * Context fit per tree node: whether a node got the right amount of context. Shape of `GET /analytics/context-fit?days=N`, written by hand like
 * `analytics.ts`. Global only: the route takes no project.
 */

/** `under` = too little context, `over` = too much, `split` = badly divided task, `fit` = right. */
export type FitVerdict = "under" | "over" | "split" | "fit";

export interface FitCounts {
  under: number;
  over: number;
  split: number;
  fit: number;
}

export interface FitLayerRow extends FitCounts {
  layer: string;
}

export interface FitEvidence {
  signal: string;
  value: number;
  threshold: number;
}

export interface FitNode {
  node_id: string;
  tree_id: string;
  layer: string;
  verdicts: FitVerdict[];
  evidence: FitEvidence[];
  given: Record<string, unknown>;
  used: Record<string, unknown>;
  rules_version: number;
  /** RFC3339. */
  computed_at: string;
}

/** Criteria 12 (initial context of the leaves) and 31 (autonomy) of the tree-autonomy spec, over the window. */
export interface FitCriteria {
  initial_context: { leaves: number; median: number | null };
  autonomy: { terminated: number; without_intervention: number; rate: number | null };
}

export interface ContextFitReport {
  days: number;
  nodes: number;
  by_verdict: FitCounts;
  by_layer: FitLayerRow[];
  recent: FitNode[];
  criteria?: FitCriteria;
}

/** What one tree's cards add up to: `GET /trees/{id}/context-fit`'s `aggregate`. */
export interface FitAggregate {
  tree_id: string;
  nodes: number;
  fit: number;
  under: number;
  over: number;
  split: number;
  fit_fraction: number;
  under_fraction: number;
  over_fraction: number;
  split_fraction: number;
  tokens: number;
  tokens_per_node: number;
  worst_node: { node_id: string; verdicts: FitVerdict[]; signals: string[] } | null;
  initial_context: { leaves: number; median: number | null };
  autonomy: { finished: boolean; without_intervention: boolean | null };
}

export interface TreeContextFit {
  tree_id: string;
  nodes: FitNode[];
  aggregate: FitAggregate;
}

export function treeContextFitPath(treeId: string): string {
  return `/trees/${encodeURIComponent(treeId)}/context-fit`;
}

export function useTreeContextFit(treeId: string) {
  return useQuery({
    queryKey: ["trees", treeId, "context-fit"] as const,
    queryFn: () => apiFetch<TreeContextFit>(treeContextFitPath(treeId)),
  });
}

export function contextFitPath(days: AnalyticsDays): string {
  return `/analytics/context-fit?days=${days}`;
}

export function useContextFit(days: AnalyticsDays) {
  return useQuery({
    queryKey: keys.analytics.contextFit(days),
    queryFn: () => apiFetch<ContextFitReport>(contextFitPath(days)),
  });
}
