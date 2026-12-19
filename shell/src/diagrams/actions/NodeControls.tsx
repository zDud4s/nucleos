// §spec diagramas-vivos 7 piece C: what the owner can do to one node without leaving the page.
import type { FleetNode, NodeMetrics } from "../../fleet/types";
import { AnswerPanel } from "./AnswerPanel";
import { ControlPanel } from "./ControlPanel";
import { InspectPanel } from "./InspectPanel";
import { MachinePanel } from "./MachinePanel";

export function NodeControls({ node, metrics }: { node: FleetNode; metrics: NodeMetrics | null }) {
  return (
    <div className="flex flex-col gap-2">
      <AnswerPanel nodeId={node.id} />
      <ControlPanel node={node} />
      <MachinePanel node={node} />
      <InspectPanel node={node} metrics={metrics} />
    </div>
  );
}
