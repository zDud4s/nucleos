// Inspect: the run's diff (files), cost, the full transcript (logs) and the agent session id.
// `useRunDiff` is RunDetail's; the transcript opens through the drawer's own panel.
import type { FleetNode, NodeMetrics } from "../../fleet/types";
import { useFleetUi } from "../../fleet/ui-context";
import { useRunDiff } from "../../data/useRunDiff";
import { Button, usd } from "../../ui";
import { Section } from "./Ring";

function Diff({ runId, alive }: { runId: number; alive: boolean }) {
  const diff = useRunDiff(runId, alive);
  const files = diff.data?.files ?? [];
  if (files.length === 0) return <span>No changes</span>;
  return (
    <ul aria-label="Changed files" className="max-h-40 overflow-y-auto">
      {files.map((f) => (
        <li key={f.path} className="flex gap-2 break-all">
          <span>{`+${f.added} −${f.removed}`}</span>
          <span>{f.path}</span>
        </li>
      ))}
      {diff.data?.truncated === true && <li>…</li>}
    </ul>
  );
}

export function InspectPanel({ node, metrics }: { node: FleetNode; metrics: NodeMetrics | null }) {
  const ui = useFleetUi();
  const alive = node.state === "busy" || node.state === "idle";
  return (
    <Section title="Inspect">
      <span className="flex flex-wrap items-center gap-2">
        {node.capabilities.full_transcript && <Button onClick={() => ui.openPanel(node.id)}>Logs</Button>}
        <span>{metrics?.cost_usd == null ? "cost —" : `cost ${usd(metrics.cost_usd)}`}</span>
      </span>
      {node.engine_session_id != null && <code className="break-all">{node.engine_session_id}</code>}
      {node.run_id !== null && <Diff runId={node.run_id} alive={alive} />}
    </Section>
  );
}
