import { useState } from "react";
import { composeCost, type Tree } from "../../data/trees";
import { Button, ErrorNote } from "../../ui";
import { DvRoot, usePause } from "../common/Pause";
import { useOpsLive } from "../common/useOps";
import { BranchPanel } from "./BranchPanel";
import { useRefreshOnSeq, useTreeDetail, useWorkNodes } from "./data";
import { buildDiagram } from "./model";
import { TreeCanvas } from "./TreeCanvas";

/**
 * D2: one tree, root → orchestrators → leaves, painted by branch state, merging towards
 * `master` or `held`. Mounted only while open, so a closed tree reads nothing.
 */
export function TreeDiagram({
  tree,
  openOps,
}: {
  tree: Tree;
  /** Replaces the `/ops/live` transport in tests. */
  openOps?: Parameters<typeof useOpsLive>[0];
}) {
  const detail = useTreeDetail(tree.id);
  const rootId = detail.data?.root_node_id ?? null;
  const work = useWorkNodes(rootId);
  const ops = useOpsLive(openOps);
  const journalSeq = Math.max(0, ...tree.branches.flatMap((branch) => branch.journal.map((entry) => entry.seq)));
  useRefreshOnSeq(tree.id, rootId, ops.seq, journalSeq);
  const [picked, setPicked] = useState<string | null>(null);

  if (detail.data === undefined) {
    return detail.isError ? (
      <ErrorNote>The diagram could not be read.</ErrorNote>
    ) : (
      <p className="text-sm text-text-faint">Reading the tree…</p>
    );
  }

  const diagram = buildDiagram(detail.data, work.data ?? []);
  const selected =
    diagram.nodes.find((node) => node.id === picked) ??
    diagram.nodes.find((node) => node.question !== null) ??
    null;

  return (
    <DvRoot className="flex flex-col gap-2">
      <div className="flex justify-end">
        <PauseToggle />
      </div>
      <TreeCanvas diagram={diagram} selected={selected?.id ?? null} onSelect={setPicked} />
      {selected === null ? null : (
        <BranchPanel
          key={selected.id}
          node={selected}
          projectId={detail.data.project_id}
          cost={composeCost(tree.cost)}
        />
      )}
    </DvRoot>
  );
}

function PauseToggle() {
  const { paused, setPaused } = usePause();
  return <Button onClick={() => setPaused(!paused)}>{paused ? "Resume motion" : "Pause motion"}</Button>;
}
