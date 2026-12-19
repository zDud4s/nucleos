// §spec diagramas-vivos 5.3: one agent session beside whatever layer is open. Everything the fleet's
// card and transcript panel offer is here; the address says which session (see operationSearch.ts).
import { Link } from "@tanstack/react-router";
import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { useJob } from "../data/fleet";
import { NodeControls } from "../diagrams/actions/NodeControls";
import { elapsed, STATE_TEXT, tokens } from "../fleet/format";
import { useFailedReconnects, useFleetStore, useLayoutVersion, useNodeEntry } from "../fleet/hooks";
import { identityOf, useParentHarness } from "../fleet/identity";
import { UNREACHABLE_AFTER } from "../fleet/limits";
import { NodeActions } from "../fleet/NodeActions";
import type { FleetStore } from "../fleet/store";
import { TermBody } from "../fleet/TermBody";
import { TranscriptPanel } from "../fleet/TranscriptPanel";
import type { FleetNode } from "../fleet/types";
import { FleetUiContext, type FleetUi } from "../fleet/ui-context";
import { useNow } from "../lib/useNow";
import { Button, Skeleton, StateView, useDelayedLoading, usd } from "../ui";
import "./fleet.css";

export interface NodeDrawerProps {
  node?: string;
  job?: number;
  onOpen(nodeId: string): void;
  onClose(): void;
}

const live = (n: FleetNode) => n.state === "busy" || n.state === "idle";

/** The session of the job's newest live run, else of its newest run. */
function sessionOfRuns(store: FleetStore, runs: ReadonlySet<number>): string | undefined {
  const mine = store.nodes().filter((n) => n.run_id !== null && runs.has(n.run_id));
  mine.sort((a, b) => Number(live(b)) - Number(live(a)) || (b.run_id ?? 0) - (a.run_id ?? 0));
  return mine[0]?.id;
}

export function NodeDrawer({ node, job, onOpen, onClose }: NodeDrawerProps) {
  "use no memo"; // `version` says the mutable store's nodes may have changed
  const store = useFleetStore();
  useLayoutVersion();
  const received = useSyncExternalStore(store.subscribeLayout, store.hasSnapshot);
  const failedReconnects = useFailedReconnects();
  const showSkeleton = useDelayedLoading(!received);
  const jobRead = useJob(node === undefined ? (job ?? null) : null);
  const runs = new Set((jobRead.data?.items ?? []).flatMap((item) => (item.run_id === null ? [] : [item.run_id])));
  const id = node ?? sessionOfRuns(store, runs);
  const entry = useNodeEntry(id ?? "");
  const [transcript, setTranscript] = useState<string | null>(null);
  const open = transcript !== null && transcript === entry?.node.id;

  const ui = useMemo<FleetUi>(
    () => ({ path: new Set<string>(), openPanel: setTranscript, select: () => undefined, toggleGroup: () => undefined }),
    [],
  );

  // Escape closes the transcript first (the panel's own handler), then the drawer.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented || open) return;
      const target = event.target;
      if (target instanceof Element && target.closest("select, input, textarea") !== null) return;
      onClose();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  const waiting = !received || (node === undefined && jobRead.isPending);

  return (
    <FleetUiContext.Provider value={ui}>
      <div
        role="dialog"
        aria-label={entry === undefined ? "Node" : `Node ${entry.node.label}`}
        className="fixed inset-y-0 right-0 z-[var(--z-overlay)] flex w-full max-w-md flex-col border-l border-current/20 bg-[var(--surface)] text-sm"
      >
        {/* The scrolling is in here, so the transcript panel covers the drawer and does not scroll away. */}
        <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-4">
        <div className="flex justify-end">
          <Button variant="ghost" onClick={onClose}>
            Close
          </Button>
        </div>
        {waiting ? (
          <>
            {showSkeleton && <Skeleton label="Loading the node" variant="card" />}
            {failedReconnects >= UNREACHABLE_AFTER && <StateView kind="error" size="inline" title="Can't reach the fleet stream, retrying" />}
          </>
        ) : entry === undefined && node === undefined && jobRead.isError ? (
          <StateView kind="error" size="inline" title="Couldn't read this job" />
        ) : entry === undefined ? (
          <StateView
            kind="empty"
            title={node === undefined ? "No session for this job" : "This session is no longer listed"}
            action={<Link to="/runs">Open Runs</Link>}
          />
        ) : (
          <Details key={entry.node.id} id={entry.node.id} onOpen={onOpen} />
        )}
        </div>
        {open && <TranscriptPanel key={transcript} id={transcript} onClose={() => setTranscript(null)} />}
      </div>
    </FleetUiContext.Provider>
  );
}

function Details({ id, onOpen }: { id: string; onOpen(id: string): void }) {
  "use no memo"; // reads the mutable store for the family links
  const store = useFleetStore();
  useLayoutVersion();
  const entry = useNodeEntry(id);
  const parentHarness = useParentHarness(entry?.node.parent_id ?? null);
  const ticking = entry !== undefined && live(entry.node);
  const now = useNow(1000, ticking);
  if (entry === undefined) return null;

  const { node, lines, metrics } = entry;
  const identity = identityOf(node, parentHarness);
  const end = node.ended_at !== null ? Date.parse(node.ended_at) : ticking ? now : metrics === null ? null : Date.parse(metrics.last_activity_at);
  const parent = node.parent_id === null ? undefined : store.getEntry(node.parent_id)?.node;
  const children = store.nodes().filter((n) => n.parent_id === node.id);

  return (
    <>
      <h2 className="text-base font-semibold break-words">{node.label}</h2>
      <p className="flex flex-wrap items-center gap-2">
        {node.role !== null && <span className="fleet-role">{node.role}</span>}
        <span className={identity.crossHarness ? "fleet-hm fleet-hm-cross" : "fleet-hm"}>{identity.text}</span>
      </p>
      <div className="fleet-ftr">
        <span className={`fleet-st fleet-st-${node.state}`}>{STATE_TEXT[node.state]}</span>
        <span className="fleet-sep" aria-hidden="true">·</span>
        <span>{end === null ? "—" : elapsed(end - Date.parse(node.started_at))}</span>
        <span className="fleet-sep" aria-hidden="true">·</span>
        <span>ctx {tokens(metrics?.context_tokens ?? null)}</span>
        <span className="fleet-sep" aria-hidden="true">·</span>
        <span>{metrics?.cost_usd == null ? "—" : usd(metrics.cost_usd)}</span>
        <span className="fleet-grow" />
        <NodeActions node={node} />
      </div>
      <TermBody lines={lines} label={node.label} card={false} />
      <NodeControls node={node} metrics={metrics} />
      {parent !== undefined && (
        <p>
          Parent:{" "}
          <button type="button" className="underline" onClick={() => onOpen(parent.id)}>
            {parent.label}
          </button>
        </p>
      )}
      {(children.length > 0 || node.done_omitted > 0) && (
        <ul aria-label="Children">
          {children.map((child) => (
            <li key={child.id}>
              <button type="button" className="underline" onClick={() => onOpen(child.id)}>
                {child.label}
              </button>{" "}
              <span className={`fleet-st fleet-st-${child.state}`}>{STATE_TEXT[child.state]}</span>
            </li>
          ))}
          {node.done_omitted > 0 && <li>{`✓ ${node.done_omitted} older finished`}</li>}
        </ul>
      )}
    </>
  );
}
