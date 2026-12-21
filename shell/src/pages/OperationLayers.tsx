// §spec diagramas-vivos: the layers under the system — the trees, then one tree's metro. Both are
// read again when the ops stream or the tree journal moves.
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { apiFetch } from "../data/client";
import { keys } from "../data/keys";
import { useBranchDiff, type Tree } from "../data/trees";
import { ErrorNote, Field, Modal, Select } from "../ui";
import { Diff } from "../ui/Diff";

/** The trees, refreshed by the ops seq. */
export function useLiveTrees(opsSeq: number, enabled = true) {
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
    enabled,
  });
}

export type LiveTrees = ReturnType<typeof useLiveTrees>;

/** The project filter of the trees, as a top-bar select. */
export function ProjectFilter({ options, project, onProject }: { options: string[]; project?: string; onProject: (project: string | undefined) => void }) {
  if (options.length < 2 && project === undefined) return null;
  return (
    <Field label="Project" labelHidden>
      <Select value={project ?? ""} onChange={(event) => onProject(event.target.value === "" ? undefined : event.target.value)}>
        <option value="">All projects</option>
        {options.map((name) => (
          <option key={name} value={name}>
            {name}
          </option>
        ))}
      </Select>
    </Field>
  );
}

export function DiffModal({ treeId, branch, onClose }: { treeId: string; branch: string | null; onClose: () => void }) {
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
