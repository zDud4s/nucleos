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

export const jobQuery = (treeId: string) => ({
  queryKey: jobKey(treeId),
  queryFn: () => apiFetch<TreeJob>(`/trees/${encodeURIComponent(treeId)}`),
  retry: false,
});

export function useTreeJob(treeId: string | null) {
  return useQuery({ ...jobQuery(treeId ?? ""), enabled: treeId !== null });
}

/** Every listed tree's job, read once each: the room's Build scene needs what each waits after. */
export function useTreeJobs(treeIds: readonly string[]) {
  const reads = useQueries({ queries: treeIds.map((id) => ({ ...jobQuery(id), staleTime: Infinity })) });
  return {
    jobs: new Map(treeIds.map((id, i) => [id, reads[i].data] as const)),
    failed: reads.some((read) => read.isError),
  };
}

/**
 * Each tree's project: `null` when it has none, `undefined` while unread. The trees overview does not
 * carry it, so it is read from each job, once.
 */
export function useTreeProjects(treeIds: readonly string[]) {
  const { jobs, failed } = useTreeJobs(treeIds);
  return {
    projects: new Map(treeIds.map((id) => [id, jobs.get(id) === undefined ? undefined : (jobs.get(id)?.project_id ?? null)] as const)),
    failed,
  };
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
    if (rootId !== null) {
      void client.invalidateQueries({ queryKey: nodesKey(rootId) }, { cancelRefetch: false });
    }
  }, [client, treeId, rootId, opsSeq, journalSeq]);
}
