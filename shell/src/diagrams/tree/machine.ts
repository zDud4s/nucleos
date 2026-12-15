import { ANY_STATE, COMPUTED_STATE, type StateMachine } from "../../data/project-states";

/** States a machine must hold to be the branch lifecycle: nothing here lists the machine itself. */
const SIGNATURE = ["building", "gating", "merged"];

/** The branch state machine among the ones the extractor read, or `null` when it read none. */
export function branchMachine(machines: StateMachine[]): StateMachine | null {
  return machines.find((machine) => SIGNATURE.every((state) => machine.states.includes(state))) ?? null;
}

export interface MachineLayout {
  states: { name: string; x: number; y: number }[];
  edges: { from: string; to: string }[];
  width: number;
  height: number;
}

const COL = 64;
const ROW = 36;
const PAD = 28;

/** Columns are the distance from an entry state, rows the order within a column. */
export function layoutMachine(machine: StateMachine): MachineLayout {
  const known = new Set(machine.states);
  const edges = new Map<string, { from: string; to: string }>();
  for (const { from, to } of machine.transitions) {
    if (from === ANY_STATE || to === COMPUTED_STATE || from === to) continue;
    if (!known.has(from) || !known.has(to)) continue;
    edges.set(`${from}>${to}`, { from, to });
  }
  const list = [...edges.values()];
  const entered = new Set(list.map((edge) => edge.to));
  let frontier = machine.states.filter((state) => !entered.has(state));
  if (frontier.length === 0) frontier = machine.states.slice(0, 1);
  const depth = new Map(frontier.map((state) => [state, 0]));
  for (let level = 1; frontier.length > 0; level += 1) {
    const next: string[] = [];
    for (const edge of list) {
      if (frontier.includes(edge.from) && !depth.has(edge.to)) {
        depth.set(edge.to, level);
        next.push(edge.to);
      }
    }
    frontier = next;
  }

  const rows = new Map<number, number>();
  const states = machine.states.map((name) => {
    const column = depth.get(name) ?? 0;
    const row = rows.get(column) ?? 0;
    rows.set(column, row + 1);
    return { name, x: PAD + column * COL, y: 12 + row * ROW };
  });
  return {
    states,
    edges: list,
    width: Math.max(0, ...states.map((state) => state.x)) + PAD,
    height: Math.max(0, ...states.map((state) => state.y)) + 24,
  };
}
