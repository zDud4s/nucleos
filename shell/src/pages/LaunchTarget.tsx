import { useState, type ReactNode } from "react";

import { useCentralMachines, type CentralProject } from "../data/central";
import { isApiRefusal } from "../data/client";
import { useCloneDefault, useTakeProject } from "../data/holder";
import { useMachines, type MachineId } from "../data/machines";
import { useCreateRun } from "../data/runs";
import { Button, Select, Tip } from "../ui";

const FOLDER_TIP =
  "A project this node does not have yet is cloned into <folder>/<slug>. " +
  "The default is <home>/NucleOS/Projects; set central.clone_parent_dir to change it for good. " +
  "On Windows avoid a path with a space.";

/** A take refused for a reason the person can act on is a short label, never a sentence. */
function refusalLabel(error: unknown): { label: string; detail: string } {
  if (isApiRefusal(error)) {
    return {
      label: error.code === "stale_epoch" ? "Holder changed" : "Take refused",
      detail: error.detail,
    };
  }
  return {
    label: "Take failed",
    detail: error instanceof Error ? error.message : "",
  };
}

/** The folder a first clone lands in, always editable; only an edit is ever sent. */
function ClonePicker({
  slug,
  folder,
  onChange,
}: {
  slug: string;
  folder: string;
  onChange: (value: string) => void;
}) {
  return (
    <div className="flex flex-wrap items-baseline gap-2">
      <Tip tip={FOLDER_TIP}>
        <span className="text-sm">Folder</span>
      </Tip>
      <input
        aria-label="Folder"
        value={folder}
        onChange={(event) => onChange(event.target.value)}
      />
      {folder.trim() !== "" && (
        <span className="font-mono text-xs text-text-muted">{`${folder.trim()}/${slug}`}</span>
      )}
    </div>
  );
}

/**
 * Where a project's run starts, and the take that makes that node its holder first. The picker is
 * the project's nodes by name, starting at the holder (this machine when nobody holds it). Nothing
 * runs until `prepare` has taken the project over, so a stale holder never starts a run.
 */
export function useLaunchTarget(project: CentralProject | undefined) {
  const central = useCentralMachines().data?.machines;
  const shellMachines = useMachines();
  const take = useTakeProject();
  const [choice, setChoice] = useState<string | null>(null);
  const [typed, setTyped] = useState<string | null>(null);
  const [failure, setFailure] = useState<{
    label: string;
    detail: string;
  } | null>(null);

  const known = Array.isArray(central) ? central : [];
  const hereId = known[0]?.machine_id;
  const holder = project?.holder ?? null;
  const nameOf = (id: string) =>
    known.find((m) => m.machine_id === id)?.name ??
    project?.machines.find((m) => m.machine_id === id)?.name ??
    id;

  // Without a remote nothing can be cloned, so only the nodes that already have the project are offered.
  const holding = project?.machines ?? [];
  const offered: { machine_id: string; name: string }[] = [];
  if (project !== undefined) {
    const pool = project.remote === null ? holding : known;
    for (const entry of [
      ...(holder ? [{ machine_id: holder.machine_id }] : []),
      ...pool,
    ]) {
      if (!offered.some((o) => o.machine_id === entry.machine_id)) {
        offered.push({
          machine_id: entry.machine_id,
          name: nameOf(entry.machine_id),
        });
      }
    }
    if (offered.length === 0 && hereId !== undefined)
      offered.push({ machine_id: hereId, name: nameOf(hereId) });
  }

  const effective =
    choice ?? holder?.machine_id ?? hereId ?? offered[0]?.machine_id ?? null;
  const target =
    effective === null
      ? undefined
      : effective === hereId
        ? { id: "here" as MachineId, reachable: true, needsPairing: false }
        : shellMachines.find((m) => m.machine_id === effective);
  const unreachable =
    target === undefined
      ? "Not paired"
      : !target.reachable
        ? target.needsPairing
          ? "Pair again"
          : "Unreachable"
        : null;

  const needsTake =
    project !== undefined &&
    holder !== null &&
    effective !== null &&
    effective !== holder.machine_id;
  const hasCopy =
    effective !== null && holding.some((m) => m.machine_id === effective);
  const cloning = needsTake && !hasCopy && project?.remote !== null;
  const defaults = useCloneDefault(
    target?.id ?? "here",
    cloning && unreachable === null,
  );
  const fallback = defaults.data?.parent_dir ?? "";
  const folder = typed ?? fallback;
  const blocked =
    unreachable ?? (cloning && folder.trim() === "" ? "Folder is empty" : null);

  async function prepare(): Promise<MachineId> {
    if (project === undefined || target === undefined || !("id" in target))
      throw new Error("no target");
    const machine = target.id;
    if (!needsTake) return machine;
    setFailure(null);
    try {
      await take.mutateAsync({
        uid: project.project_uid,
        machine,
        ...(cloning && typed !== null && typed.trim() !== fallback
          ? { parentDir: typed.trim() }
          : {}),
      });
    } catch (error) {
      setFailure(refusalLabel(error));
      throw error;
    }
    return machine;
  }

  const view: ReactNode =
    project === undefined ? null : (
      <div className="flex flex-col gap-2">
        <label className="flex items-baseline gap-2 text-sm">
          Runs on
          <Select
            aria-label="Launch node"
            value={effective ?? ""}
            title={unreachable ?? undefined}
            onChange={(event) => {
              setChoice(event.target.value);
              setFailure(null);
            }}
          >
            {offered.map((node) => (
              <option key={node.machine_id} value={node.machine_id}>
                {node.machine_id === hereId && holder === null
                  ? "This machine"
                  : node.name}
              </option>
            ))}
          </Select>
        </label>
        {unreachable !== null && (
          <span
            data-tone="danger"
            className="text-xs text-tone-danger-fg"
            title={unreachable}
          >
            {unreachable}
          </span>
        )}
        {cloning && (
          <ClonePicker
            slug={project.slug}
            folder={folder}
            onChange={setTyped}
          />
        )}
        {failure !== null && (
          <span
            data-tone="danger"
            className="text-xs text-tone-danger-fg"
            title={failure.detail}
          >
            {failure.label}
          </span>
        )}
      </div>
    );

  return {
    active: project !== undefined && offered.length > 0,
    view,
    blocked,
    prepare,
    target: target && "id" in target ? target.id : null,
  };
}

/** The picker with its own Launch: take first when another node was chosen, then create the run. */
export function LaunchTarget({
  project,
  prompt,
}: {
  project: CentralProject;
  prompt: string;
}) {
  const launch = useLaunchTarget(project);
  const create = useCreateRun();
  return (
    <div className="flex flex-col gap-2">
      {launch.view}
      <Button
        variant="primary"
        disabled={launch.blocked !== null || create.isPending}
        title={launch.blocked ?? undefined}
        onClick={() => {
          void launch
            .prepare()
            .then((machine) =>
              create.mutateAsync({
                prompt,
                project_id: project.slug,
                cwd: null,
                mode: "shadow",
                steerable: false,
                machine,
              }),
            )
            .catch(() => undefined);
        }}
      >
        Launch
      </Button>
    </div>
  );
}
