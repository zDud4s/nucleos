/**
 * The state machine, drawn from the extracted machine alone: every node is a state the code
 * declares, every link a transition it declares. No arrows; position reads left to right, and a
 * link that goes back runs through a lane under the nodes.
 */
import type { StateMachine } from "../../data/project-states";
import { layoutMachine } from "../../project/states-model";
import {
  CometLayer,
  Glyph,
  LinkPath,
  OuterArc,
  hueFor,
  octilinearVertices,
  roundedPath,
  type OpsStore,
  type StateKey,
} from "../common";
import { stateKey, stateLabel } from "./model";

const R = 14;
const GAP_X = 108;
const GAP_Y = 68;
const PAD = 48;

/** State -> hue for the lit node. An unknown state stays neutral rather than borrow a meaning. */
const HUE_OF: Record<string, StateKey> = {
  running: "running",
  green: "done",
  flakecheck: "red",
  bisect: "red",
  probe: "red",
  reported: "red",
  reverting: "red",
  reverted: "red",
  fixbranch: "red",
};

interface Point {
  x: number;
  y: number;
}

export interface Placed {
  /** Every state, keyed by {@link stateKey}. */
  nodes: Map<string, Point & { id: string }>;
  /** Each drawn link as its segments, keyed `from>to`. */
  links: Map<string, { from: Point; to: Point }[]>;
  width: number;
  height: number;
}

export function placeMachine(machine: StateMachine): Placed {
  const layout = layoutMachine(machine);
  const nodes: Placed["nodes"] = new Map();
  for (const node of layout.nodes) {
    nodes.set(stateKey(node.id), { id: node.id, x: PAD + node.column * GAP_X, y: PAD + node.row * GAP_Y });
  }
  // A declared state no edge touches is still a state.
  let lone = 0;
  for (const id of machine.states) {
    if (nodes.has(stateKey(id))) continue;
    nodes.set(stateKey(id), { id, x: PAD + lone * GAP_X, y: PAD + layout.rows * GAP_Y });
    lone += 1;
  }
  const bottom = Math.max(PAD, ...[...nodes.values()].map((n) => n.y));
  const links: Placed["links"] = new Map();
  let lanes = 0;
  for (const edge of layout.edges) {
    const a = nodes.get(stateKey(edge.from));
    const b = nodes.get(stateKey(edge.to));
    if (!a || !b || a === b) continue;
    const key = `${stateKey(edge.from)}>${stateKey(edge.to)}`;
    if (b.x > a.x) {
      links.set(key, [{ from: { x: a.x + R, y: a.y }, to: { x: b.x - R, y: b.y } }]);
    } else {
      lanes += 1;
      const via = { x: (a.x + b.x) / 2 + (a.x === b.x ? GAP_X / 2 : 0), y: bottom + 28 + lanes * 10 };
      links.set(key, [
        { from: { x: a.x, y: a.y + R }, to: via },
        { from: via, to: { x: b.x, y: b.y + R } },
      ]);
    }
  }
  const width = PAD * 2 + Math.max(0, ...[...nodes.values()].map((n) => n.x - PAD));
  return { nodes, links, width, height: bottom + 48 + lanes * 10 };
}

/** A segment ordered left to right, the only direction the shared octilinear geometry handles. */
export function leftToRight({ from, to }: { from: Point; to: Point }) {
  return from.x <= to.x ? { from, to } : { from: to, to: from };
}

/** The drawn geometry of a segment, walked in the direction of travel. */
export function travelPath(segment: { from: Point; to: Point }): string {
  const { from, to } = leftToRight(segment);
  const points = octilinearVertices(from, to);
  return roundedPath(from === segment.from ? points : points.reverse());
}

export function MachineSkeleton({
  placed,
  current,
  store,
}: {
  placed: Placed;
  /** The state the data points at, or null when there is no data. */
  current: string | null;
  store: OpsStore;
}) {
  const lit = current === null ? null : stateKey(current);
  return (
    <svg
      role="img"
      aria-label="Post-merge gate state machine"
      width={placed.width}
      height={placed.height}
      viewBox={`0 0 ${placed.width} ${placed.height}`}
    >
      {[...placed.links].map(([key, segments]) => (
        <g key={key} aria-label={key.replace(">", " to ")}>
          {segments.map((segment, i) => (
            <LinkPath key={i} {...leftToRight(segment)} linkKey={key} />
          ))}
        </g>
      ))}
      {[...placed.nodes].map(([key, node]) => {
        const on = key === lit;
        const hue = hueFor(on ? (HUE_OF[key] ?? "neutral") : "neutral");
        return (
          <g
            key={node.id}
            data-node={stateLabel(node.id)}
            data-current={on}
            aria-current={on ? "step" : undefined}
            aria-label={on ? `${stateLabel(node.id)}: current` : stateLabel(node.id)}
          >
            <circle cx={node.x} cy={node.y} r={R} fill={on ? hue : "none"} stroke={hue} strokeWidth={on ? 3 : 1.5} />
            {/* `held` waits inside a second ring, so it never reads as `idle` (trap 7). */}
            {key === "held" ? <circle cx={node.x} cy={node.y} r={R - 6} fill="none" stroke={hue} strokeWidth={1.5} data-held="true" /> : null}
            {/* `covered` is a tip nobody tested, never a tick (trap 6). */}
            {key === "covered" ? <Glyph x={node.x} y={node.y} kind="question" /> : null}
            {key === "green" ? <Glyph x={node.x} y={node.y} kind="done" /> : null}
            {on && key === "running" ? (
              <OuterArc cx={node.x} cy={node.y} r={R + 5} state="running" kind="track" working="segment" />
            ) : null}
            <text x={node.x} y={node.y + R + 14} textAnchor="middle" fontSize={11} fill="currentColor" fontWeight={on ? 600 : 400}>
              {stateLabel(node.id)}
            </text>
          </g>
        );
      })}
      <CometLayer
        store={store}
        resolve={(row) => {
          if (row.entity_kind !== "postgate" || row.from === null) return null;
          const segments = placed.links.get(`${stateKey(row.from)}>${stateKey(row.to)}`);
          if (!segments) return null;
          return segments.map(travelPath).join(" ");
        }}
      />
    </svg>
  );
}
