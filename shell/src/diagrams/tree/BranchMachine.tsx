import type { StateMachine } from "../../data/project-states";
import { LinkPath } from "../common/encoding.tsx";
import { hueFor, LINK_NEUTRAL } from "../common/encoding";
import { BRANCH_HUE } from "./model";

const COL = 72;
const ROW = 28;

/** Columns by distance from the states nothing leads into; unreached states go last. */
function ranks(machine: StateMachine): Map<string, number> {
  const targets = new Set(machine.transitions.filter((t) => t.from !== t.to).map((t) => t.to));
  let frontier = machine.states.filter((s) => !targets.has(s));
  if (frontier.length === 0) frontier = machine.states.slice(0, 1);
  const rank = new Map<string, number>(frontier.map((s) => [s, 0]));
  for (let depth = 1; frontier.length > 0; depth++) {
    const next: string[] = [];
    for (const t of machine.transitions) {
      if (frontier.includes(t.from) && !rank.has(t.to)) {
        rank.set(t.to, depth);
        next.push(t.to);
      }
    }
    frontier = next;
  }
  for (const s of machine.states) if (!rank.has(s)) rank.set(s, 0);
  return rank;
}

/**
 * The branch state machine in miniature, drawn from the extracted skeleton, current state lit.
 * A state never seen in this project's data is grey and says so; without that data none is marked.
 */
export function BranchMachine({
  machine,
  current,
  observed = null,
}: {
  machine: StateMachine;
  current: string;
  observed?: readonly string[] | null;
}) {
  const rank = ranks(machine);
  const used = new Map<number, number>();
  const at = new Map<string, { x: number; y: number }>();
  for (const state of machine.states) {
    const col = rank.get(state) ?? 0;
    const row = used.get(col) ?? 0;
    used.set(col, row + 1);
    at.set(state, { x: 36 + col * COL, y: 14 + row * ROW });
  }
  const width = 72 + Math.max(0, ...rank.values()) * COL;
  const height = 28 + Math.max(0, ...used.values()) * ROW;
  const pairs = new Map(machine.transitions.map((t) => [`${t.from}>${t.to}`, t]));
  return (
    <div className="overflow-x-auto">
      <svg width={width} height={height} role="img" aria-label="Branch state machine">
        {[...pairs.entries()].map(([key, t]) => {
          const from = at.get(t.from);
          const to = at.get(t.to);
          return from && to && t.from !== t.to ? <LinkPath key={key} from={from} to={to} width={1} linkKey={key} /> : null;
        })}
        {machine.states.map((state) => {
          const p = at.get(state) as { x: number; y: number };
          const lit = state === current;
          const never = !lit && observed !== null && !observed.includes(state);
          return (
            <g
              key={state}
              data-machine-state={state}
              data-lit={lit ? "true" : "false"}
              data-never-observed={never ? "true" : undefined}
            >
              <title>{never ? `${state} · nunca observado` : state}</title>
              <circle cx={p.x} cy={p.y} r={lit ? 6 : 4} fill={lit ? hueFor(BRANCH_HUE[state] ?? "neutral") : LINK_NEUTRAL} />
              {lit || never ? (
                <text x={p.x} y={p.y + 15} textAnchor="middle" fontSize={lit ? 10 : 8} fill="currentColor">
                  {never ? "nunca observado" : state}
                </text>
              ) : null}
            </g>
          );
        })}
      </svg>
    </div>
  );
}
