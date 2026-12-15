import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { apiFetch } from "../../data/client";
import { POLL } from "../../data/poll";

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
}

export interface TreeJob {
  id: string;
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
}

export interface NodeTree {
  root_id: string;
  nodes: WorkNode[];
}

const jobKey = (treeId: string) => ["tree-diagram", "job", treeId] as const;
const nodesKey = (rootId: string | null) => ["tree-diagram", "nodes", rootId] as const;

export function useTreeJob(treeId: string) {
  return useQuery({
    queryKey: jobKey(treeId),
    queryFn: () => apiFetch<TreeJob>(`/trees/${encodeURIComponent(treeId)}`),
    refetchInterval: POLL.trees,
    retry: false,
  });
}

export function useNodeTree(rootId: string | null) {
  return useQuery({
    queryKey: nodesKey(rootId),
    queryFn: () => apiFetch<NodeTree>(`/nodes/tree/${encodeURIComponent(rootId ?? "")}?view=brief`),
    refetchInterval: POLL.trees,
    enabled: rootId !== null,
    retry: false,
  });
}

/**
 * Reads again as soon as the ops stream or the tree journal moves past a new seq. The queries'
 * own interval stays as the fallback when there is no stream.
 */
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
