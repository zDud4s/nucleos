// The machine, from the node: git requests of its project that wait on somebody (cancel a stuck gate,
// clear a dead request) and the run's heavy slot (free it). Reuses `useVcsWaiting`,
// `useDismissVcsRequest` and `useCancelSlotOwner`; the cancel is `POST /vcs/requests/{id}/cancel`.
import type { FleetNode } from "../../fleet/types";
import { useCancelSlotOwner } from "../../data/fleet";
import { useDismissVcsRequest, useVcsWaiting } from "../../data/waiting";
import { Button, ErrorNote } from "../../ui";
import { useCancelVcsRequest } from "./api";
import { Section } from "./Ring";

function Request({ id, op, status }: { id: number; op: string; status: string }) {
  const cancel = useCancelVcsRequest();
  const dismiss = useDismissVcsRequest();
  return (
    <div className="flex flex-wrap items-center gap-2">
      <span>{`${op} · ${status}`}</span>
      <Button disabled={cancel.isPending} onClick={() => cancel.mutate(id)}>
        Cancel
      </Button>
      <Button disabled={dismiss.isPending} onClick={() => dismiss.mutate(id)}>
        Clear
      </Button>
      {(cancel.isError || dismiss.isError) && <ErrorNote>Refused.</ErrorNote>}
    </div>
  );
}

function FreeSlot({ runId }: { runId: number }) {
  const free = useCancelSlotOwner();
  return (
    <span className="flex items-center gap-2">
      <Button disabled={free.isPending} onClick={() => free.mutate({ kind: "run", id: runId })}>
        Free slot
      </Button>
      {free.isError && <ErrorNote>Refused.</ErrorNote>}
    </span>
  );
}

export function MachinePanel({ node }: { node: FleetNode }) {
  const waiting = useVcsWaiting();
  const rows = (waiting.data ?? []).filter((r) => node.project !== null && r.project_id === node.project);
  const live = node.state === "busy" || node.state === "idle";
  const slot = live && node.run_id !== null;
  if (rows.length === 0 && !slot) return null;
  return (
    <Section title="Machine" count={rows.length}>
      {rows.map((r) => (
        <Request key={r.id} id={r.id} op={r.op} status={r.status} />
      ))}
      {slot && node.run_id !== null && <FreeSlot runId={node.run_id} />}
    </Section>
  );
}
