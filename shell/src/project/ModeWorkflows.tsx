import { Workflows } from "./Workflows";
// The shared frame first, so this tab's own sheet always lands after it in the cascade.
import "../pages/workspace.css";
import "./mode-workflows.css";

/**
 * "How does this get developed?"
 *
 * A workflow is a graph of how work moves through a project. This mode does not invent a
 * vocabulary; it names what is there.
 *
 * **The socket is separate from the picture.** A bundle in a library, a pin in the project carrying
 * an origin and a hash, an overlay of what this project changes, and the drift between the two are
 * all decided by hashing bytes, independent of the graph's format. The canvas is drawn on top and
 * can use whatever format it likes without moving any of it.
 */

export interface ModeWorkflowsProps {
  projectId: string;
}

export function ModeWorkflows({ projectId }: ModeWorkflowsProps) {
  return (
    <div className="ws-page ws-flows">
      <Workflows projectId={projectId} />
    </div>
  );
}
