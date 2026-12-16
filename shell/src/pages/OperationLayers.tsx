// §spec diagramas-vivos: the layers under the system — the trees, then one tree's metro. Both are
// read again when the ops stream or the tree journal moves.
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { BriefingPanel } from "../app/BriefingPanel";
import { apiFetch } from "../data/client";
import { keys } from "../data/keys";
import { composeCost, useBranchDiff, type Tree } from "../data/trees";
import type { OpsStore } from "../diagrams/common/opsStore";
import { useTreeProjects } from "../diagrams/tree/data";
import { Button, ErrorNote, Field, Modal, Select } from "../ui";
import { Diff } from "../ui/Diff";
import { NO_PROJECT } from "./operationSearch";
import { TreeDetail } from "./OperationTree";

/** The trees, refreshed by the ops seq. */
export function useLiveTrees(opsSeq: number) {
  const client = useQueryClient();
  const seen = useRef(opsSeq);
  useEffect(() => {
    if (seen.current === opsSeq) return;
    seen.current = opsSeq;
    void client.invalidateQueries({ queryKey: keys.trees.all }, { cancelRefetch: false });
  }, [client, opsSeq]);
  return useQuery({
    queryKey: keys.trees.all,
    queryFn: async () => (await apiFetch<{ trees: Tree[] }>("/journal/trees")).trees,
  });
}

export type LiveTrees = ReturnType<typeof useLiveTrees>;

/** How many trees are waiting on the owner. */
function headlineFor(trees: Tree[]): string {
  const waiting = trees.filter((tree) => tree.waiting !== null).length;
  return waiting === 0 ? "Nothing is waiting for you" : `${waiting} waiting for you`;
}

export function TreesLayer({
  trees,
  onOpen,
  project,
  onProject,
}: {
  trees: LiveTrees;
  onOpen: (treeId: string) => void;
  /** The project filter; absent is all projects. */
  project?: string;
  onProject: (project: string | undefined) => void;
}) {
  const [briefing, setBriefing] = useState(false);
  const { projects, failed } = useTreeProjects((trees.data ?? []).map((tree) => tree.id));
  if (trees.data === undefined) {
    return trees.isError ? <ErrorNote>The trees could not be read.</ErrorNote> : null;
  }
  /** The tree's project as the filter names it; `undefined` while unread. */
  const nameOf = (treeId: string) => {
    const id = projects.get(treeId);
    return id === null ? NO_PROJECT : id;
  };
  const names = new Set([...projects.keys()].map(nameOf).filter((name) => name !== undefined));
  if (project !== undefined) names.add(project); // a filter whose trees left stays selectable
  const options = [...names].sort((a, b) => Number(a === NO_PROJECT) - Number(b === NO_PROJECT) || a.localeCompare(b));
  const shown = project === undefined ? trees.data : trees.data.filter((tree) => nameOf(tree.id) === project);
  return (
    <div className="flex flex-col gap-3">
      <div data-own className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-sm">{headlineFor(trees.data)}</p>
        <div className="flex items-center gap-2">
          {options.length < 2 && project === undefined ? null : (
            <Field label="Project" labelHidden>
              <Select
                value={project ?? ""}
                onChange={(event) => onProject(event.target.value === "" ? undefined : event.target.value)}
              >
                <option value="">All projects</option>
                {options.map((name) => (
                  <option key={name} value={name}>
                    {name}
                  </option>
                ))}
              </Select>
            </Field>
          )}
          <Button onClick={() => setBriefing(true)}>Briefing</Button>
        </div>
      </div>
      {project !== undefined && failed ? <ErrorNote>Some projects could not be read.</ErrorNote> : null}
      {shown.length === 0 ? (
        <p className="text-sm text-text-faint">No trees.</p>
      ) : (
        <ul aria-label="Trees" className="flex flex-wrap gap-3">
          {shown.map((tree) => (
            <li key={tree.id}>
              <button
                type="button"
                data-enter={tree.id}
                className="flex flex-col items-start gap-1 rounded-lg border border-border px-4 py-3 text-left"
                onClick={() => onOpen(tree.id)}
              >
                <span className="text-sm">{tree.title}</span>
                {nameOf(tree.id) === undefined ? null : (
                  <span className="text-xs text-text-faint" data-testid={`tree-project-${tree.id}`}>
                    {nameOf(tree.id)}
                  </span>
                )}
                <span className="text-xs text-text-faint" data-testid={`tree-state-${tree.id}`}>
                  {tree.waiting === null ? tree.state : "Waiting for you"}
                </span>
                <span className="text-xs text-text-faint">{composeCost(tree.cost)}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
      <BriefingPanel open={briefing} onOpenChange={setBriefing} />
    </div>
  );
}

function DiffModal({ treeId, branch, onClose }: { treeId: string; branch: string | null; onClose: () => void }) {
  const diff = useBranchDiff(treeId, branch ?? "", branch !== null);
  return (
    <Modal
      open={branch !== null}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title={branch === null ? "Diff" : `Diff: ${branch}`}
      size="lg"
    >
      {diff.isError ? <ErrorNote>The diff could not be read.</ErrorNote> : null}
      {diff.data === undefined ? null : diff.data.trim() === "" ? (
        <p className="text-sm text-text-faint">No changes.</p>
      ) : (
        <Diff text={diff.data} label={`Diff of ${branch ?? "branch"}`} />
      )}
    </Modal>
  );
}

export function TreeLayer({ treeId, trees, store }: { treeId: string; trees: LiveTrees; store: OpsStore }) {
  const [branch, setBranch] = useState<string | null>(null);
  if (trees.data === undefined) {
    return trees.isError ? <ErrorNote>The trees could not be read.</ErrorNote> : null;
  }
  const tree = trees.data.find((t) => t.id === treeId);
  if (tree === undefined) return <p className="text-sm text-text-faint">Tree not found.</p>;
  return (
    <>
      <TreeDetail key={tree.id} tree={tree} store={store} onViewDiff={setBranch} />
      <DiffModal treeId={tree.id} branch={branch} onClose={() => setBranch(null)} />
    </>
  );
}
