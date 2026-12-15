import { useProjectStates } from "../../data/project-states";
import { SELECTION_CYAN, hueFor, type StateKey } from "../common/encoding";
import { LinkPath } from "../common/encoding.tsx";
import { branchMachine, layoutMachine } from "./machine";

/**
 * The branch state machine in miniature, with the current state lit. Its states and transitions
 * are the ones the daemon's extractor read from the code; when it read none, this says so.
 */
export function MiniMachine({
  projectId,
  current,
  hue,
}: {
  projectId: string | null;
  current: string;
  hue: StateKey;
}) {
  const states = useProjectStates(projectId);
  const machine = states.data === undefined ? null : branchMachine(states.data.machines);

  if (machine === null) {
    return (
      <p className="text-xs text-text-faint">
        {states.data === undefined
          ? `State: ${current}`
          : `State: ${current}. The map read no branch state machine from the code, so none is drawn.`}
      </p>
    );
  }

  const layout = layoutMachine(machine);
  const at = new Map(layout.states.map((state) => [state.name, state]));
  return (
    <svg
      role="img"
      aria-label={`Branch state machine, now ${current}`}
      width={layout.width}
      height={layout.height}
      viewBox={`0 0 ${layout.width} ${layout.height}`}
      className="max-w-full"
    >
      {layout.edges.map((edge) => (
        <LinkPath
          key={`${edge.from}>${edge.to}`}
          linkKey={`${edge.from}>${edge.to}`}
          from={at.get(edge.from)!}
          to={at.get(edge.to)!}
          width={1}
        />
      ))}
      {layout.states.map((state) => {
        const lit = state.name === current;
        return (
          <g key={state.name} data-machine-state={state.name} data-current={lit ? "true" : "false"}>
            <circle
              cx={state.x}
              cy={state.y}
              r={5}
              fill={lit ? hueFor(hue) : "none"}
              stroke={lit ? SELECTION_CYAN : hueFor("neutral")}
              strokeWidth={lit ? 2 : 1}
            />
            <text x={state.x} y={state.y + 15} textAnchor="middle" fontSize={9} fill="currentColor">
              {state.name}
            </text>
          </g>
        );
      })}
    </svg>
  );
}
