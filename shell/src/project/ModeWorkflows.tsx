import { Workflows } from "./Workflows";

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
  // No wrapper: a flex column around one child spaced nothing, and `Workflows` owns its own rhythm.
  return <Workflows projectId={projectId} />;
}
