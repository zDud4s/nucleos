import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "../../data/client";
import { POLL } from "../../data/poll";

/** One branch of the job manifest, as `GET /trees/{id}` sends it. */
export interface JobBranch {
  name: string;
  state: string;
  node_id?: string | null;
  parent?: string | null;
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
  manifest: { branches: Record<string, JobBranch>; landing?: string | null };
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

export function useTreeJob(treeId: string) {
  return useQuery({
    queryKey: ["tree-diagram", "job", treeId],
    queryFn: () => apiFetch<TreeJob>(`/trees/${encodeURIComponent(treeId)}`),
    refetchInterval: POLL.trees,
    retry: false,
  });
}

export function useNodeTree(rootId: string | null) {
  return useQuery({
    queryKey: ["tree-diagram", "nodes", rootId],
    queryFn: () => apiFetch<NodeTree>(`/nodes/tree/${encodeURIComponent(rootId ?? "")}?view=brief`),
    refetchInterval: POLL.trees,
    enabled: rootId !== null,
    retry: false,
  });
}
