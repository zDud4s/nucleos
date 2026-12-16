// §spec diagramas-vivos 5.3: the agent half of the fleet inside Operação. Every session the daemon
// sees, as a forest read left to right: a circle per node, hue for its state, the label and no more.
import { Link } from "@tanstack/react-router";
import { useMemo, useState, useSyncExternalStore, type KeyboardEvent } from "react";
import { DvRoot, Waves, hueFor, opacityForAge, type StateKey } from "../diagrams/common";
import { STATE_TEXT } from "../fleet/format";
import { useFailedReconnects, useFleetStore, useLayoutVersion, useNodeEntry } from "../fleet/hooks";
import { layoutForest, type GroupInfo } from "../fleet/layout";
import { UNREACHABLE_AFTER } from "../fleet/limits";
import { TopBar } from "../fleet/TopBar";
import type { NodeState } from "../fleet/types";
import { usePageKeys } from "../project/pageKeys";
import { Button, Skeleton, StateView, useDelayedLoading, usePaletteGroup } from "../ui";
import "./fleet.css";

export const HUE_OF: Readonly<Record<NodeState, StateKey>> = { busy: "running", idle: "waiting", done: "done", lost: "red" };

const ROW = 30;
const INDENT = 28;
const RADIUS = 6;
const LABEL_MAX = 70;

type Row =
  | { kind: "project"; key: string; name: string }
  | { kind: "node"; key: string; depth: number; parent: string | null }
  | { kind: "group"; key: string; depth: number; parent: string | null; group: GroupInfo };

export interface AgentsLayerProps {
  /** The project filter; undefined is all of them. */
  project: string | undefined;
  onProject(project: string | undefined): void;
  onOpen(nodeId: string): void;
}

export function AgentsLayer({ project, onProject, onOpen }: AgentsLayerProps) {
  "use no memo"; // the compiler drops `version`, which only appears in dependency arrays, and caches the mutable store reads
  const store = useFleetStore();
  const version = useLayoutVersion();
  const received = useSyncExternalStore(store.subscribeLayout, store.hasSnapshot);
  const failedReconnects = useFailedReconnects();
  const showSkeleton = useDelayedLoading(!received);
  const [onlyActive, setOnlyActive] = useState(false);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set<string>());

  const toggleActive = () => setOnlyActive((v) => !v);
  usePaletteGroup({
    id: "fleet-actions",
    heading: "Quick actions",
    items: [{ id: "fleet-active", label: "Only what is running", match: "only active running", shortcut: "A", run: toggleActive }],
  });
  usePageKeys({ a: toggleActive });

  // The fleet's own layout decides what is shown and folded; only the shape of the drawing is ours.
  const rows = useMemo(() => {
    const drawn = layoutForest(store.nodes(), { size: "terminal", onlyActive, project: project ?? null, expanded });
    const parentOf = new Map(drawn.edges.map((e) => [e.target, e.source]));
    const depthOf = new Map<string, number>();
    const out: Row[] = [];
    let band: string | null = null;
    // `drawn.nodes` is in reading order: a parent, then its children.
    for (const placed of drawn.nodes) {
      const parent = parentOf.get(placed.id) ?? null;
      const depth = parent === null ? 0 : (depthOf.get(parent) ?? 0) + 1;
      depthOf.set(placed.id, depth);
      if (placed.project !== band) {
        band = placed.project;
        out.push({ kind: "project", key: `project:${band}`, name: band });
      }
      if (placed.group === null) out.push({ kind: "node", key: placed.id, depth, parent });
      else out.push({ kind: "group", key: placed.id, depth, parent, group: placed.group });
    }
    return out;
  }, [store, version, onlyActive, project, expanded]);

  const toggleGroup = (parentId: string) =>
    setExpanded((previous) => {
      const next = new Set(previous);
      if (!next.delete(parentId)) next.add(parentId);
      return next;
    });

  const at = new Map(rows.map((row, i) => [row.key, { x: 14 + (row.kind === "project" ? 0 : row.depth * INDENT), y: i * ROW + ROW / 2 }]));
  const deepest = rows.reduce((max, row) => (row.kind === "project" ? max : Math.max(max, row.depth)), 0);
  const width = 14 + deepest * INDENT + 640;

  return (
    <section aria-label="Agents">
      <TopBar
        project={project ?? null}
        onProject={(name) => onProject(name ?? undefined)}
        onlyActive={onlyActive}
        onOnlyActive={setOnlyActive}
      />
      {!received ? (
        <>
          {showSkeleton && <Skeleton label="Loading the fleet" variant="card" />}
          {failedReconnects >= UNREACHABLE_AFTER && <StateView kind="error" size="inline" title="Can't reach the fleet stream, retrying" />}
        </>
      ) : rows.length === 0 ? (
        store.nodes().length > 0 && project !== undefined ? (
          <StateView
            kind="empty"
            title="Nothing matches this project"
            action={
              <Button variant="ghost" onClick={() => onProject(undefined)}>
                Show all projects
              </Button>
            }
          />
        ) : (
          <StateView kind="empty" title="Nothing is running" action={<Link to="/runs">Open Runs</Link>} />
        )
      ) : (
        <DvRoot className="overflow-x-auto">
          <svg width={width} height={rows.length * ROW} role="group" aria-label="Agent sessions">
            {rows.map((row) => {
              if (row.kind === "project" || row.parent === null) return null;
              const from = at.get(row.parent);
              const to = at.get(row.key);
              if (from === undefined || to === undefined) return null;
              return <path key={`edge:${row.key}`} d={`M ${from.x} ${from.y + RADIUS} V ${to.y} H ${to.x - RADIUS}`} fill="none" stroke="currentColor" opacity={0.5} />;
            })}
            {rows.map((row) => {
              const { x, y } = at.get(row.key)!;
              if (row.kind === "project") {
                return (
                  <text key={row.key} x={4} y={y + 4} fill="currentColor" fontSize={12} fontWeight={600}>
                    {row.name}
                  </text>
                );
              }
              if (row.kind === "group") {
                const { group } = row;
                return (
                  <g
                    key={row.key}
                    role="button"
                    tabIndex={0}
                    aria-expanded={group.open}
                    onClick={() => toggleGroup(group.parentId)}
                    onKeyDown={onPress(() => toggleGroup(group.parentId))}
                    className="cursor-pointer"
                  >
                    {group.omitted > 0 && <title>{`${group.omitted} older ones are no longer listed`}</title>}
                    <text x={x - RADIUS} y={y + 4} fill="currentColor" fontSize={13}>
                      {`✓ ${group.count} finished`}
                    </text>
                  </g>
                );
              }
              return <AgentRow key={row.key} id={row.key} x={x} y={y} onOpen={onOpen} />;
            })}
          </svg>
        </DvRoot>
      )}
    </section>
  );
}

const onPress = (run: () => void) => (event: KeyboardEvent) => {
  if (event.key !== "Enter" && event.key !== " ") return;
  event.preventDefault();
  run();
};

/** One session. It reads its own record, so news about another node leaves it alone. */
function AgentRow({ id, x, y, onOpen }: { id: string; x: number; y: number; onOpen(id: string): void }) {
  const entry = useNodeEntry(id);
  if (entry === undefined) return null;
  const { node } = entry;
  const state = HUE_OF[node.state];
  const age = node.ended_at === null ? 0 : Date.now() - Date.parse(node.ended_at);
  const label = node.label.length > LABEL_MAX ? `${node.label.slice(0, LABEL_MAX)}…` : node.label;
  return (
    <g
      role="button"
      tabIndex={0}
      aria-label={`${node.label}, ${STATE_TEXT[node.state]}`}
      data-state={node.state}
      opacity={opacityForAge(age, { state })}
      onClick={() => onOpen(node.id)}
      onKeyDown={onPress(() => onOpen(node.id))}
      className="cursor-pointer"
    >
      <title>{`${node.label}: ${STATE_TEXT[node.state]}${node.pinned ? ", pinned" : ""}`}</title>
      {node.state === "idle" && <Waves cx={x} cy={y} r={RADIUS} />}
      <circle cx={x} cy={y} r={RADIUS} fill={hueFor(state)} />
      {node.state === "busy" && (
        <circle
          className="dv-working-segment"
          cx={x}
          cy={y}
          r={RADIUS + 3}
          fill="none"
          stroke={hueFor(state)}
          strokeWidth={2}
          strokeDasharray={`${((RADIUS + 3) * Math.PI) / 3} ${(RADIUS + 3) * 2 * Math.PI}`}
        />
      )}
      <text x={x + RADIUS + 10} y={y + 4} fill="currentColor" fontSize={13}>
        {label}
      </text>
    </g>
  );
}
