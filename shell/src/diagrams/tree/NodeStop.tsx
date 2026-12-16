// §spec diagramas-vivos 6.1: stopping the run of one tree node, asked before it fires.
import { useEffect, useRef, useState } from "react";
import { useLiveRuns } from "../../data/fleet";
import { useCancelRun } from "../../data/runs";
import { Button, ErrorNote } from "../../ui";

function StopRun({ runId, label }: { runId: number; label: string }) {
  const cancel = useCancelRun();
  const [armed, setArmed] = useState(false);
  const stop = useRef<HTMLButtonElement>(null);
  const no = useRef<HTMLButtonElement>(null);
  const wasArmed = useRef(false);

  useEffect(() => {
    if (armed) no.current?.focus();
    else if (wasArmed.current) stop.current?.focus();
    wasArmed.current = armed;
  }, [armed]);

  if (!armed) {
    return (
      <>
        <Button
          ref={stop}
          variant="danger"
          aria-label={`Stop ${label}`}
          disabled={cancel.isPending}
          onClick={() => {
            cancel.reset();
            setArmed(true);
          }}
        >
          Stop
        </Button>
        {cancel.isError ? <ErrorNote>The run could not be stopped.</ErrorNote> : null}
      </>
    );
  }
  return (
    // A dialog, so the page's Escape (go up a layer) stands aside while it is open.
    <span
      role="dialog"
      aria-label="Confirm stop"
      className="flex items-center gap-2"
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        event.stopPropagation();
        setArmed(false);
      }}
    >
      <span>Stop this run?</span>
      <Button
        variant="danger"
        onClick={() => {
          cancel.mutate(runId);
          setArmed(false);
        }}
      >
        Yes
      </Button>
      <Button ref={no} onClick={() => setArmed(false)}>
        No
      </Button>
    </span>
  );
}

/**
 * A stop for each of `runIds` still live. The journal closes a run some time after it ends, so the
 * live list has the last word.
 */
export function NodeStop({ label, runIds }: { label: string; runIds: readonly number[] }) {
  const live = useLiveRuns();
  const liveIds = new Set((live.data ?? []).map((run) => run.id));
  return (
    <>
      {runIds
        .filter((id) => liveIds.has(id))
        .map((id) => (
          <StopRun key={id} runId={id} label={label} />
        ))}
    </>
  );
}
