import { useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { apiFetch } from "../../data/client";

/** One branch of the job manifest, as `GET /trees/{id}` sends it. */
export interface JobBranch {
  name: string;
  state: string;
  node_id?: string | null;
  parent?: string | null;
  merge_request_id?: unknown;
  conflict_request_id?: unknown;
  park?: {
    waits_for?: string | string[] | null;
    decision_id?: string | null;
    reason?: string | null;
    question?: string | null;
  } | null;
  /** Timed facts. All optional: branches recorded before the daemon kept them have none. */
  fix_attempts?: { at: string; k: number; cap: number }[];
  fix_cap?: number;
  rescue?: { at: string } | null;
  gates?: { at: string; verdict: string; failed_tests?: string[] }[];
  reviews?: { at: string }[];
  merged_at?: string;
  dropped_at?: string;
}

/** The fix ladder of one branch. Optional on the wire: without it no attempt number is shown. */
export interface Ladder {
  fixes: number;
  fix_cap: number;
  rescued: boolean;
}

export interface OpenDecision {
  id: string;
  branch: string | null;
  node_id: string | null;
  question: string;
  /** When the auto_default clock started or ends; without either no deadline track is drawn. */
  created_at?: string;
  deadline_at?: string;
}

export interface TreeJob {
  id: string;
  created_at?: string;
  root_node_id: string;
  project_id: string | null;
  feature_branch: string | null;
  state: string;
  waiting_after: { tree?: string; reason?: string } | null;
  manifest: {
    branches: Record<string, JobBranch>;
    landing?: string | null;
    final_fix?: { state?: string | null } | null;
  };
  pending_starts: { name: string; since: string; reason: string }[];
  open_decisions: OpenDecision[];
  ladder?: Record<string, Ladder>;
}

export interface WorkNode {
  id: string;
  parent_id: string | null;
  depth: number;
  kind: string;
  title: string;
  status: string;
  created_at?: string | null;
  updated_at?: string | null;
  closed_at?: string | null;
}

export interface NodeTree {
  root_id: string;
  nodes: WorkNode[];
}

const jobKey = (treeId: string) => ["tree-diagram", "job", treeId] as const;
const nodesKey = (rootId: string | null) => ["tree-diagram", "nodes", rootId] as const;

const jobQuery = (treeId: string) => ({
  queryKey: jobKey(treeId),
  queryFn: () => apiFetch<TreeJob>(`/trees/${encodeURIComponent(treeId)}`),
  retry: false,
});

export function useTreeJob(treeId: string) {
  return useQuery(jobQuery(treeId));
}

/**
 * Each tree's project: `null` when it has none, `undefined` while unread. The trees overview does not
 * carry it, so it is read from each job, once.
 */
export function useTreeProjects(treeIds: readonly string[]) {
  const reads = useQueries({ queries: treeIds.map((id) => ({ ...jobQuery(id), staleTime: Infinity })) });
  return {
    projects: new Map(
      treeIds.map((id, i) => {
        const job = reads[i].data;
        return [id, job === undefined ? undefined : (job.project_id ?? null)] as const;
      }),
    ),
    failed: reads.some((read) => read.isError),
  };
}

/** The part of a tree journal entry that says which run a node opened or ended. */
export interface RunFact {
  node_id: string | null;
  kind: string;
  payload: { run_id?: number; cost_usd?: number } | null;
}

/** One node's own runs: what the ended ones cost, and the ones the journal has not closed. */
export interface NodeRuns {
  closed: number;
  usd: number;
  open: number[];
}

const journalKey = (treeId: string) => ["tree-diagram", "journal", treeId] as const;

export function useTreeJournal(treeId: string) {
  return useQuery({
    queryKey: journalKey(treeId),
    queryFn: () => apiFetch<{ entries: RunFact[] }>(`/trees/${encodeURIComponent(treeId)}/journal`),
    retry: false,
  });
}

export function runsByNode(entries: readonly RunFact[]): Map<string, NodeRuns> {
  const closedIds = new Set(entries.filter((e) => e.kind === "run_closed").map((e) => e.payload?.run_id));
  const out = new Map<string, NodeRuns>();
  for (const { node_id, kind, payload } of entries) {
    const runId = payload?.run_id;
    if (node_id === null || runId === undefined || (kind !== "run_opened" && kind !== "run_closed")) continue;
    const runs = out.get(node_id) ?? { closed: 0, usd: 0, open: [] };
    out.set(node_id, runs);
    if (kind === "run_closed") {
      runs.closed += 1;
      runs.usd += payload?.cost_usd ?? 0;
    } else if (!closedIds.has(runId)) {
      runs.open.push(runId);
    }
  }
  return out;
}

export function useNodeTree(rootId: string | null) {
  return useQuery({
    queryKey: nodesKey(rootId),
    queryFn: () => apiFetch<NodeTree>(`/nodes/tree/${encodeURIComponent(rootId ?? "")}?view=brief`),
    enabled: rootId !== null,
    retry: false,
  });
}

/** Reads again as soon as the ops stream or the tree journal moves past a new seq. */
export function useRefreshOnSeq(treeId: string, rootId: string | null, opsSeq: number, journalSeq: number) {
  const client = useQueryClient();
  const seen = useRef<string | null>(null);
  useEffect(() => {
    const mark = `${opsSeq}/${journalSeq}`;
    const first = seen.current === null;
    if (seen.current === mark) return;
    seen.current = mark;
    if (first) return;
    void client.invalidateQueries({ queryKey: jobKey(treeId) }, { cancelRefetch: false });
    void client.invalidateQueries({ queryKey: journalKey(treeId) }, { cancelRefetch: false });
    if (rootId !== null) {
      void client.invalidateQueries({ queryKey: nodesKey(rootId) }, { cancelRefetch: false });
    }
  }, [client, treeId, rootId, opsSeq, journalSeq]);
}
