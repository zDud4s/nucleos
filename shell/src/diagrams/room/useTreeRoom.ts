// What the room reads for the tree layers: one tree's job and nodes for its metro. Re-read when the ops
// stream moves.
import { useMemo } from "react";
import { buildTree, type TreeNodeModel } from "../tree/model";
import { useNodeTree, useRefreshOnSeq, useTreeJob, type TreeJob } from "../tree/data";

export interface LiveTreeModel {
  job: TreeJob;
  model: TreeNodeModel[];
}

/** One tree, as the metro reads it; `data` is null while unread or when `treeId` is null. */
export function useLiveTree(treeId: string | null, opsSeq: number): { data: LiveTreeModel | null; error: boolean } {
  const job = useTreeJob(treeId);
  const rootId = job.data?.root_node_id ?? null;
  const nodes = useNodeTree(rootId);
  useRefreshOnSeq(treeId ?? "", rootId, opsSeq, 0);
  const data = useMemo(
    () => (job.data?.manifest?.branches && nodes.data?.nodes ? { job: job.data, model: buildTree(job.data, nodes.data, Date.now()) } : null),
    [job.data, nodes.data],
  );
  return { data, error: job.isError || nodes.isError };
}
