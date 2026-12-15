import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { apiFetch } from "../../data/client";
import { POLL } from "../../data/poll";

/** The parts of `GET /trees/{id}` this view reads. Everything a tree may lack is optional. */
export interface ManifestBranch {
  name: string;
  state: string;
  node_id?: string | null;
  parent?: string | null;
  park?: {
    question?: string | null;
    decision_id?: string | null;
    waits_for?: string | null;
  } | null;
  merge_request_id?: unknown;
  conflict_request_id?: unknown;
}

export interface TreeDetail {
  id: string;
  root_node_id: string | null;
  project_id: string | null;
  feature_branch: string | null;
  state: string;
  waiting_after?: { tree: string; since?: string; reason?: string | null } | null;
  manifest: {
    branches: Record<string, ManifestBranch>;
    landing?: string | null;
    land_failure?: unknown;
    final_fix?: { state?: string | null } | null;
  };
  pending_starts?: { name: string; since?: string; reason?: string | null }[];
  open_decisions?: {
    id: string;
    branch?: string | null;
    question?: string | null;
  }[];
}

/** A work node of `GET /nodes/tree/{root}`: the hierarchy, not the paint. */
export interface WorkNode {
  id: string;
  parent_id: string | null;
  depth: number;
  kind: string;
}

export const detailKey = (treeId: string) => ["trees", "detail", treeId] as const;
export const nodesKey = (rootId: string) => ["trees", "nodes", rootId] as const;

export function useTreeDetail(treeId: string) {
  return useQuery({
    queryKey: detailKey(treeId),
    queryFn: () => apiFetch<TreeDetail>(`/trees/${encodeURIComponent(treeId)}`),
    refetchInterval: POLL.trees,
  });
}

export function useWorkNodes(rootId: string | null) {
  return useQuery({
    queryKey: nodesKey(rootId ?? ""),
    queryFn: async () =>
      (await apiFetch<{ nodes?: WorkNode[] }>(`/nodes/tree/${encodeURIComponent(rootId ?? "")}?view=brief`))
        .nodes ?? [],
    enabled: rootId !== null && rootId !== "",
    refetchInterval: POLL.trees,
  });
}

/**
 * Reads the tree again as soon as something moved: the ops stream's `seq` or the newest
 * `tree_journal` seq. The queries keep polling, so a silent stream only makes this slower.
 */
export function useRefreshOnSeq(treeId: string, rootId: string | null, opsSeq: unknown, journalSeq: number) {
  const client = useQueryClient();
  const seen = useRef<string | null>(null);
  useEffect(() => {
    const mark = `${String(opsSeq)}/${journalSeq}`;
    const first = seen.current === null;
    if (seen.current === mark) return;
    seen.current = mark;
    if (first) return;
    void client.invalidateQueries({ queryKey: detailKey(treeId) }, { cancelRefetch: false });
    if (rootId !== null) {
      void client.invalidateQueries({ queryKey: nodesKey(rootId) }, { cancelRefetch: false });
    }
  }, [client, treeId, rootId, opsSeq, journalSeq]);
}
