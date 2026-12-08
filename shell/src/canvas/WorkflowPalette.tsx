// §spec editor-visual-de-workflows
import { Button } from "../ui";
import type { NodeKindRaw } from "./workflow-draft";
import { ShapeIcon } from "./WorkflowCanvas";

const KINDS: readonly { kind: NodeKindRaw; label: string }[] = [
  { kind: "agent", label: "Agent" },
  { kind: "command", label: "Command" },
  { kind: "decision", label: "Decision" },
  { kind: "fan", label: "Fan" },
];

/** The four things a node can be, as buttons that add one. */
export function WorkflowPalette({ onAdd }: { onAdd: (kind: NodeKindRaw) => void }) {
  return (
    <div role="group" aria-label="Add node" className="flex flex-wrap items-center gap-1.5">
      {KINDS.map(({ kind, label }) => (
        <Button key={kind} variant="ghost" onClick={() => onAdd(kind)}>
          <span className="flex items-center gap-1.5">
            <ShapeIcon shape={kind} />
            {label}
          </span>
        </Button>
      ))}
    </div>
  );
}
