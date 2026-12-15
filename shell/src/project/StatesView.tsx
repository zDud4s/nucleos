import { DAEMON_NAME } from "../copy";
import { useId, useState } from "react";
import {
  ANY_STATE,
  COMPUTED_STATE,
  useProjectStates,
  type StateMachine,
} from "../data/project-states";
import { LINK_NEUTRAL, SELECTION_CYAN } from "../diagrams/common/encoding";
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
import { Button, ErrorNote, Skeleton } from "../ui";

/**
 * The lifecycles the code draws: one graph per (table, column), every edge labelled with the
 * functions that make it and every transition anchored to the line that does it.
 */

const NODE_W = 124;
const NODE_H = 30;
const GAP_X = 70;
const GAP_Y = 22;
const PAD = 16;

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
      <p
        className="ws-map-quiet"
        title="Nothing in this project's source sets a status with a guard."
      >
        No state machines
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
                aria-pressed={selected?.kind === entity.kind && selected.id === i.id}
                title={`${i.cause} · ${formatAge(i.age_s)} in ${i.state}`}
                onClick={() => onSelect(entity.kind, i.id)}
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

function Graph({
  title,
  layout,
  overlay,
}: {
  title: string;
  layout: MachineLayout;
  overlay: Overlay;
}) {
  const marker = `arrow-${useId().replace(/[^a-zA-Z0-9]/g, "")}`;
  const centre = new Map(
    layout.nodes.map((n) => [
      n.id,
      {
        x: PAD + n.column * (NODE_W + GAP_X) + NODE_W / 2,
        y: PAD + n.row * (NODE_H + GAP_Y) + NODE_H / 2,
      },
    ]),
  );
  const width = PAD * 2 + layout.columns * NODE_W + Math.max(layout.columns - 1, 0) * GAP_X;
  const height = PAD * 2 + layout.rows * NODE_H + Math.max(layout.rows - 1, 0) * GAP_Y;

  return (
    <svg
      role="img"
      aria-label={`States of ${title}`}
      viewBox={`0 0 ${width} ${height}`}
      width={width}
      height={height}
      style={{ maxWidth: "100%", height: "auto" }}
    >
      <defs>
        <marker
          id={marker}
          viewBox="0 0 10 10"
          refX="9"
          refY="5"
          markerWidth="7"
          markerHeight="7"
          orient="auto-start-reverse"
        >
          <path d="M 0 0 L 10 5 L 0 10 z" fill="var(--text-muted)" />
        </marker>
      </defs>
      {layout.edges.map((edge) => {
        const a = centre.get(edge.from);
        const b = centre.get(edge.to);
        if (a === undefined || b === undefined) return null;
        const label = edge.functions.join(", ");
        const key = `${edge.from}->${edge.to}`;
        const weight = overlay.weights.get(key) ?? 0;
        const onPath = overlay.pathEdges.has(key);
        const stroke = onPath ? SELECTION_CYAN : "var(--text-muted)";
        const strokeWidth = onPath ? Math.max(edgeWidth(weight), 2) : edgeWidth(weight);
        const hint = `${weight} in the last 24 h`;
        if (edge.from === edge.to) {
          const top = a.y - NODE_H / 2;
          const [l, r] = [a.x - 12, a.x + 12];
          return (
            <g key={key} data-edge={key} data-weight={weight}>
              <title>{hint}</title>
              <path
                d={`M ${l} ${top} C ${l} ${top - 22}, ${r} ${top - 22}, ${r} ${top}`}
                fill="none"
                stroke={stroke}
                strokeWidth={strokeWidth}
                markerEnd={`url(#${marker})`}
              />
              <text x={a.x} y={top - 14} textAnchor="middle" fontSize="10" fill="var(--text-muted)">
                {label}
              </text>
            </g>
          );
        }
        // Clip both ends at the node boxes so the arrow head stays visible.
        const dx = b.x - a.x;
        const dy = b.y - a.y;
        const reach = Math.min(
          dx === 0 ? Infinity : NODE_W / 2 / Math.abs(dx),
          dy === 0 ? Infinity : NODE_H / 2 / Math.abs(dy),
        );
        const x1 = a.x + dx * reach;
        const y1 = a.y + dy * reach;
        const x2 = b.x - dx * reach;
        const y2 = b.y - dy * reach;
        return (
          <g key={key} data-edge={key} data-weight={weight}>
            <title>{hint}</title>
            <line
              x1={x1}
              y1={y1}
              x2={x2}
              y2={y2}
              stroke={stroke}
              strokeWidth={strokeWidth}
              markerEnd={`url(#${marker})`}
            />
            <text
              x={(x1 + x2) / 2}
              y={(y1 + y2) / 2 - 4}
              textAnchor="middle"
              fontSize="10"
              fill="var(--text-muted)"
            >
              {label}
            </text>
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
            {never ? <title>nunca observado</title> : null}
            <rect
              x={c.x - NODE_W / 2}
              y={c.y - NODE_H / 2}
              width={NODE_W}
              height={NODE_H}
              rx={never ? 3 : 8}
              fill="none"
              stroke={onPath ? SELECTION_CYAN : never ? LINK_NEUTRAL : "var(--text-muted)"}
              strokeWidth={onPath ? 2 : 1}
            />
            <text
              x={c.x}
              y={c.y + (never ? 0 : 4)}
              textAnchor="middle"
              fontSize="12"
              fill={never ? LINK_NEUTRAL : "var(--text)"}
            >
              {count === undefined || never ? n.label : `${n.label} · ${count}`}
            </text>
            {never ? (
              <text x={c.x} y={c.y + 11} textAnchor="middle" fontSize="9" fill={LINK_NEUTRAL}>
                nunca observado
              </text>
            ) : null}
          </g>
        );
      })}
    </svg>
  );
}
