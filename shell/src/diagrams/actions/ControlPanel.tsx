// Work control for one node: say something to its live run, and end its tree. Both reuse what the
// pages already call (`useSteerRun`, `useAbandonTree`). Pause, resume, priority and retry have no
// daemon route yet, so nothing is drawn for them.
import { useState } from "react";
import { useAbandonTree } from "../../data/trees";
import { useSteerRun } from "../../data/runs";
import type { FleetNode } from "../../fleet/types";
import { Button, ErrorNote } from "../../ui";
import { Section } from "./Ring";

const LIVE = (node: FleetNode) => node.state === "busy" || node.state === "idle";

function Say({ runId }: { runId: number }) {
  const steer = useSteerRun(runId);
  const [text, setText] = useState("");
  return (
    <form
      className="flex flex-col gap-1"
      onSubmit={(event) => {
        event.preventDefault();
        if (text.trim() === "") return;
        steer.mutate(text.trim(), { onSuccess: () => setText("") });
      }}
    >
      <textarea
        aria-label="Tell the agent"
        className="rounded border border-current/30 bg-transparent p-1"
        rows={2}
        value={text}
        onChange={(event) => setText(event.target.value)}
      />
      <span className="flex items-center gap-2">
        <Button type="submit" disabled={steer.isPending || text.trim() === ""}>
          Send
        </Button>
        {steer.isError && <ErrorNote>Not sent.</ErrorNote>}
      </span>
    </form>
  );
}

function Abandon({ treeId }: { treeId: string }) {
  const abandon = useAbandonTree();
  const [armed, setArmed] = useState(false);
  if (!armed) {
    return (
      <span className="flex items-center gap-2">
        <Button variant="danger" onClick={() => { abandon.reset(); setArmed(true); }}>
          Abandon tree
        </Button>
        {abandon.isError && <ErrorNote>Refused, live branches?</ErrorNote>}
      </span>
    );
  }
  return (
    <span
      role="group"
      aria-label="Confirm abandon"
      className="flex items-center gap-2"
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        event.stopPropagation();
        setArmed(false);
      }}
    >
      <span>Abandon this tree?</span>
      <Button
        variant="danger"
        onClick={() => {
          abandon.mutate({ id: treeId, reason: "abandoned from the node drawer", force: false });
          setArmed(false);
        }}
      >
        Yes
      </Button>
      <Button onClick={() => setArmed(false)}>No</Button>
    </span>
  );
}

export function ControlPanel({ node }: { node: FleetNode }) {
  const live = LIVE(node);
  const canSay = live && node.run_id !== null && node.capabilities.stop;
  const isRoot = node.parent_id === null && live;
  if (!canSay && !isRoot) return null;
  return (
    <Section title="Control">
      {canSay && node.run_id !== null && <Say runId={node.run_id} />}
      {isRoot && <Abandon treeId={node.root_id} />}
    </Section>
  );
}
