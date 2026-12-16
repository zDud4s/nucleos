import { DAEMON_NAME } from "../copy";
import { useState } from "react";
import {
  ANY_STATE,
  COMPUTED_STATE,
  useProjectStates,
  type StateMachine,
} from "../data/project-states";
import {
  LINK_NEUTRAL,
  SELECTION_CYAN,
  octilinearVertices,
  roundedPath,
  type Pt,
} from "../diagrams/common/encoding";
import {
  edgeWidth,
  entityForTable,
  formatAge,
  useInstancePath,
  useStatesLive,
  type LiveEntity,
} from "../diagrams/states/useStatesLive";
import { absolutePath } from "../data/project-code";
import { editorRemoteNote, openInVscode } from "../lib/vscode";
import { layoutMachine, type MachineLayout } from "./states-model";
import { Button, ErrorNote, Skeleton, Tip } from "../ui";

/**
 * The lifecycles the code draws: one graph per (table, column), every edge labelled with the
 * functions that make it and every transition anchored to the line that does it.
 */

const COL = 180;
const ROW = 64;
const R = 10;
const PAD = 16;
/** Height of one routed edge's lane, above (skips a column) or below (goes back) the nodes. */
const LANE = 18;
/** How far from a node's centre a routed edge turns, clear of the labels under the nodes. */
const STUB = 82;

export function StatesView({ projectId, entity }: { projectId: string; entity?: string }) {
  const states = useProjectStates(projectId);
  const live = useStatesLive(projectId);
  const [failed, setFailed] = useState(false);
  const [selected, setSelected] = useState<{ kind: string; id: string } | null>(null);
  const path = useInstancePath(projectId, selected?.kind ?? null, selected?.id ?? null);

  if (states.isError && states.data === undefined) {
    return (
      <ErrorNote>
        The {DAEMON_NAME} could not read this project&rsquo;s state machines.{" "}
        <Button variant="quiet" onClick={() => void states.refetch()} disabled={states.isFetching}>
          {states.isFetching ? "Reading…" : "Read it again"}
        </Button>
      </ErrorNote>
    );
  }
  if (states.data === undefined) {
    return <Skeleton label="Reading the state machines" variant="lines" lines={3} />;
  }
  const { root, machines } = states.data;
  if (machines.length === 0) {
    return (
      <p className="ws-map-quiet">
        <Tip tip="Nothing in this project's source sets a status with a guard.">
          <span>No state machines</span>
        </Tip>
      </p>
    );
  }

  // A linked entity's machines lead; the rest keep their order.
  const linked = machines.filter((machine) => machine.table === entity);
  const ordered = [...linked, ...machines.filter((machine) => machine.table !== entity)];

  const open = (path: string, line: number) => {
    setFailed(false);
    openInVscode(absolutePath(root, path) ?? path, line).catch(() => setFailed(true));
  };

  return (
    <div className="ws-map-stack">
      {failed ? (
        <ErrorNote>
          {editorRemoteNote() ?? (
            <>
              VS Code gave no reply. Is it installed, and does it open <code>vscode://</code> links on
              this machine?
            </>
          )}
        </ErrorNote>
      ) : null}
      {entity !== undefined && linked.length === 0 ? (
        <p className="ws-map-quiet">No state machine for {entity}</p>
      ) : null}
      {ordered.map((machine) => (
        <Machine
          key={`${machine.table}.${machine.column}`}
          machine={machine}
          onOpen={open}
          entity={entityForTable(live.data, machine.table)}
          selected={selected}
          onSelect={(kind, id) =>
            setSelected((now) => (now?.kind === kind && now.id === id ? null : { kind, id }))
          }
          steps={Array.isArray(path.data) ? path.data : []}
        />
      ))}
    </div>
  );
}

interface Overlay {
  /** Count of instances now in each state; `undefined` when the log names no entity here. */
  counts: Map<string, number> | undefined;
  /** States of the machine the log has never shown. */
  never: Set<string>;
  /** Transitions of the window per edge key. */
  weights: Map<string, number>;
  /** Edge keys and states of the selected instance's path. */
  pathEdges: Set<string>;
  pathStates: Set<string>;
}

function overlayOf(
  machine: StateMachine,
  entity: LiveEntity | undefined,
  selected: { kind: string; id: string } | null,
  steps: { from: string | null; to: string }[],
): Overlay {
  const mine = entity !== undefined && selected?.kind === entity.kind;
  const pathEdges = new Set<string>();
  const pathStates = new Set<string>();
  if (mine) {
    for (const step of steps) {
      pathStates.add(step.to);
      if (step.from !== null) {
        pathStates.add(step.from);
        pathEdges.add(`${step.from}->${step.to}`);
      }
    }
  }
  if (entity === undefined) {
    return { counts: undefined, never: new Set(), weights: new Map(), pathEdges, pathStates };
  }
  const observed = new Set(entity.observed);
  return {
    counts: new Map(entity.counts.map((c) => [c.state, c.count])),
    never: new Set(
      machine.states.filter((s) => s !== ANY_STATE && s !== COMPUTED_STATE && !observed.has(s)),
    ),
    weights: new Map(entity.edges.map((e) => [`${e.from}->${e.to}`, e.count])),
    pathEdges,
    pathStates,
  };
}

function Machine({
  machine,
  onOpen,
  entity,
  selected,
  onSelect,
  steps,
}: {
  machine: StateMachine;
  onOpen: (path: string, line: number) => void;
  entity: LiveEntity | undefined;
  selected: { kind: string; id: string } | null;
  onSelect: (kind: string, id: string) => void;
  steps: { from: string | null; to: string; cause: string; at: string }[];
}) {
  const title = `${machine.table}.${machine.column}`;
  const layout = layoutMachine(machine);
  const overlay = overlayOf(machine, entity, selected, steps);
  const chosen =
    entity !== undefined && selected?.kind === entity.kind
      ? entity.instances.find((i) => i.id === selected.id)
      : undefined;
  return (
    <section aria-label={title} className="ui-panel">
      <div className="ui-panel-head">
        <h3 className="ui-panel-title ws-mono">{title}</h3>
        <div className="ui-panel-aside">
          <span className="ws-figure">{machine.transitions.length}</span>
        </div>
      </div>
      <div className="ui-panel-body">
      <div className="ws-map-ground">
        <Graph title={title} layout={layout} overlay={overlay} />
      </div>
      {entity !== undefined && entity.instances.length > 0 ? (
        <ul className="ws-list" aria-label={`Instances of ${entity.kind}`}>
          {entity.instances.map((i) => (
            <li key={i.id} className="ws-li">
              <Button
                variant="link"
                aria-pressed={selected?.kind === entity.kind && selected.id === i.id}                onClick={() => onSelect(entity.kind, i.id)}
              >
                {`${entity.kind} ${i.id}`}
              </Button>
              <span className="ws-li-name">
                {i.state} · {formatAge(i.age_s)} · {i.cause}
              </span>
            </li>
          ))}
        </ul>
      ) : null}
      {chosen !== undefined && steps.length > 0 ? (
        <ol className="ws-list" aria-label={`Path of ${chosen.id}`}>
          {steps.map((s) => (
            <li key={`${s.at}:${s.to}`} className="ws-li">
              <span className="ws-li-name">
                {s.from ?? "∅"} → {s.to} · {s.cause}
              </span>
            </li>
          ))}
        </ol>
      ) : null}
      <ul className="ws-list">
        {machine.transitions.map((t, index) => (
          <li key={`${t.path}:${t.line}:${index}`} className="ws-li">
            <span className="ws-li-name">
              {t.from} → {t.to} · {t.function ?? "top level"}
            </span>
            <Button variant="link" onClick={() => onOpen(t.path, t.line)}>
              {`${t.path}:${t.line}`}
            </Button>
          </li>
        ))}
      </ul>
      </div>
    </section>
  );
}

/** A routed edge: out of `a`, along the lane at `y`, into `b` from the left. All octilinear. */
function viaLane(a: Pt, b: Pt, y: number): Pt[] {
  return [
    { x: a.x + R, y: a.y },
    { x: a.x + STUB, y: a.y },
    { x: a.x + STUB, y },
    { x: b.x - STUB, y },
    { x: b.x - STUB, y: b.y },
    { x: b.x - R, y: b.y },
  ];
}

/** A state that re-enters itself: a small octilinear loop on top of its circle. */
function selfLoop(c: Pt): Pt[] {
  const top = c.y - R;
  return [
    { x: c.x - 4, y: top },
    { x: c.x - 14, y: top - 10 },
    { x: c.x - 14, y: top - 14 },
    { x: c.x + 14, y: top - 14 },
    { x: c.x + 14, y: top - 10 },
    { x: c.x + 4, y: top },
  ];
}

/**
 * The machine as circles and octilinear links, read left to right, without arrow heads: a link
 * to the next column is direct, one that skips columns runs above, and one that goes back (or
 * stays in its column) runs below.
 */
function Graph({
  title,
  layout,
  overlay,
}: {
  title: string;
  layout: MachineLayout;
  overlay: Overlay;
}) {
  const column = new Map(layout.nodes.map((n) => [n.id, n.column]));
  const span = (e: { from: string; to: string }) =>
    (column.get(e.to) ?? 0) - (column.get(e.from) ?? 0);
  const skipping = layout.edges.filter((e) => span(e) > 1);
  const back = layout.edges.filter((e) => e.from !== e.to && span(e) <= 0);
  const top = PAD + skipping.length * LANE + 36;
  const centre = new Map<string, Pt>(
    layout.nodes.map((n) => [n.id, { x: PAD + n.column * COL + COL / 2, y: top + n.row * ROW }]),
  );
  const floor = top + Math.max(layout.rows - 1, 0) * ROW + R + 34;
  const width = PAD * 2 + layout.columns * COL;
  const height = floor + back.length * LANE + PAD;

  return (
    <svg
      role="img"
      aria-label={`States of ${title}`}
      viewBox={`0 0 ${width} ${height}`}
      width={width}
      height={height}
      style={{ maxWidth: "100%", height: "auto" }}
    >
      {layout.edges.map((edge) => {
        const a = centre.get(edge.from);
        const b = centre.get(edge.to);
        if (a === undefined || b === undefined) return null;
        const key = `${edge.from}->${edge.to}`;
        const weight = overlay.weights.get(key) ?? 0;
        const onPath = overlay.pathEdges.has(key);
        const stroke = onPath ? SELECTION_CYAN : LINK_NEUTRAL;
        const strokeWidth = onPath ? Math.max(edgeWidth(weight), 2) : edgeWidth(weight);
        let points: Pt[];
        let label: Pt;
        if (edge.from === edge.to) {
          points = selfLoop(a);
          label = { x: a.x, y: a.y - R - 22 };
        } else if (span(edge) === 1) {
          points = octilinearVertices({ x: a.x + R, y: a.y }, { x: b.x - R, y: b.y });
          label = { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 - 8 };
        } else {
          const y =
            span(edge) > 1
              ? PAD + skipping.indexOf(edge) * LANE + 8
              : floor + back.indexOf(edge) * LANE;
          points = viaLane(a, b, y);
          label = { x: (a.x + b.x) / 2, y: y - 7 };
        }
        return (
          <g key={key} data-edge={key} data-weight={weight}>
            <path d={roundedPath(points)} fill="none" stroke={stroke} strokeWidth={strokeWidth} />
            <foreignObject
              x={label.x - 80}
              y={label.y - 8}
              width={160}
              height={16}
              style={{ overflow: "visible" }}
            >
              <div
                style={{
                  textAlign: "center",
                  fontSize: 10,
                  lineHeight: "16px",
                  color: "var(--text-muted)",
                }}
              >
                <Tip tip={`${edge.from} → ${edge.to} · ${weight} in the last 24 h`}>
                  <span>{edge.functions.join(", ")}</span>
                </Tip>
              </div>
            </foreignObject>
          </g>
        );
      })}
      {layout.nodes.map((n) => {
        const c = centre.get(n.id);
        if (c === undefined) return null;
        const never = overlay.never.has(n.id);
        const count = overlay.counts?.get(n.id);
        const onPath = overlay.pathStates.has(n.id);
        return (
          <g key={n.id} data-state={n.id} data-never={never ? "true" : undefined}>
            <circle
              cx={c.x}
              cy={c.y}
              r={R}
              fill="none"
              stroke={onPath ? SELECTION_CYAN : never ? LINK_NEUTRAL : "var(--text-muted)"}
              strokeWidth={onPath ? 2 : 1}
            />
            <text
              x={c.x}
              y={c.y + R + 13}
              textAnchor="middle"
              fontSize="12"
              fill={never ? LINK_NEUTRAL : "var(--text)"}
            >
              {count === undefined || never ? n.label : `${n.label} · ${count}`}
            </text>
            {never ? (
              <text x={c.x} y={c.y + R + 24} textAnchor="middle" fontSize="9" fill={LINK_NEUTRAL}>
                nunca observado
              </text>
            ) : null}
          </g>
        );
      })}
    </svg>
  );
}
