// §spec diagramas-vivos D5: why is it slow? Three queues side by side, x = queue -> running.
import { useMemo } from "react";
import { hueFor, linkColor, octilinearPath, opacityForAge } from "../common/encoding";
import { Glyph, LinkPath, OuterArc, Waves } from "../common/encoding.tsx";
import { CometLayer } from "../common/Comet";
import { DvRoot, usePause } from "../common/Pause";
import { isSkeletonStale, StaleBadge } from "../common/StaleBadge";
import type { OpsStore } from "../common/opsStore";
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import { formatAge } from "../journey/model";
import {
  COLUMN_W,
  FREE_R,
  MAX_ROWS,
  NODE_R,
  QUEUE_X,
  ROW_H,
  SLOT_X,
  lanePoints,
  returnPath,
  rowY,
} from "./layout";
import { buildLanes, kindOfEntity, type HeavyStatus, type Lane, type QueueKind, type Unit } from "./model";
import { useCapacitySources, type Fetcher } from "./useCapacitySources";
import { Tip } from "../../ui";
import "./capacity.css";

export interface CapacityProps {
  snapshot: OpsSnapshot | null;
  /** Transitions after the snapshot, newest last. */
  recent?: readonly OpsTransition[];
  /** The live store, when there is one: only its real events move a comet. */
  store?: OpsStore;
  fetcher?: Fetcher;
}

const COLUMNS: Record<QueueKind, number> = { verify: 1, merge: 2 };

export function Capacity(props: CapacityProps) {
  return (
    <DvRoot className="capacity">
      <Queues {...props} />
    </DvRoot>
  );
}

const short = (text: string): string => (text.length > 16 ? `${text.slice(0, 15)}…` : text);
const basename = (path: string): string => path.split(/[\\/]/).filter(Boolean).pop() ?? path;

/** The hover and focus target over a drawn circle: what is not a label or a value opens from it. */
function Hit({ x, y, name, tip }: { x: number; y: number; name: string; tip: string }) {
  return (
    <foreignObject x={x - NODE_R} y={y - NODE_R} width={NODE_R * 2} height={NODE_R * 2} style={{ overflow: "visible" }}>
      <Tip tip={tip}>
        <span className="capacity-hit" role="img" aria-label={name} style={{ width: NODE_R * 2, height: NODE_R * 2 }} />
      </Tip>
    </foreignObject>
  );
}

function Node({ x, row, unit }: { x: number; row: number; unit: Unit }) {
  const y = rowY(row);
  const age = unit.ageS === null ? null : formatAge(unit.ageS);
  // The return reason has its own tip, on the way back.
  const details = [unit.label, age, unit.priority === null ? null : `priority ${unit.priority}`];
  return (
    <g data-unit={unit.id} data-state={unit.state}>
      <g opacity={unit.ageS === null ? 1 : opacityForAge(unit.ageS * 1000, { state: unit.state })}>
        {unit.state === "waiting" ? <Waves cx={x} cy={y} r={NODE_R} /> : null}
        <circle className="capacity-node" cx={x} cy={y} r={NODE_R} stroke={hueFor(unit.state)} />
        {unit.state === "running" || unit.state === "stuck" ? (
          <OuterArc cx={x} cy={y} r={NODE_R + 4} state={unit.state} kind="track" working="segment" strokeWidth={2} />
        ) : null}
        <text className="capacity-label" x={x} y={y + NODE_R + 14} textAnchor="middle">
          {short(unit.priority === null ? unit.label : `p${unit.priority} ${unit.label}`)}
        </text>
      </g>
      <Hit x={x} y={y} name={unit.label} tip={details.filter(Boolean).join(", ")} />
    </g>
  );
}

/** A group of units past the last drawn row. */
function More({ x, row, k }: { x: number; row: number; k: number }) {
  return (
    <g data-more={k}>
      <circle className="capacity-node" cx={x} cy={rowY(row)} r={NODE_R} stroke={hueFor("neutral")} />
      <Glyph x={x} y={rowY(row)} kind="plus" k={k} size={9} />
    </g>
  );
}

function Head({ column, name, occupancy, hint }: { column: number; name: string; occupancy: string; hint: string }) {
  const x = column * COLUMN_W;
  return (
    <g>
      <text className="capacity-name" x={x + QUEUE_X - NODE_R} y={16}>
        {name}
      </text>
      <foreignObject x={x + SLOT_X + NODE_R - 100} y={2} width={100} height={20} style={{ overflow: "visible" }}>
        <div className="capacity-occupancy">
          <Tip tip={hint}>
            <span data-occupancy={name}>{occupancy}</span>
          </Tip>
        </div>
      </foreignObject>
      {/* The two sides are named once, over the first unit column. */}
      {column === Math.min(...Object.values(COLUMNS)) ? (
        <>
          <text className="capacity-label" x={x + QUEUE_X} y={36} textAnchor="middle">
            queue
          </text>
          <text className="capacity-label" x={x + SLOT_X} y={36} textAnchor="middle">
            running
          </text>
        </>
      ) : null}
    </g>
  );
}

function LaneLink({ column }: { column: number }) {
  const [from, to] = lanePoints(column);
  return <LinkPath from={from} to={to} linkKey={`lane-${column}`} />;
}

function UnitColumn({ kind, lane, name, occupancy, hint }: { kind: QueueKind; lane: Lane; name: string; occupancy: string; hint: string }) {
  const column = COLUMNS[kind];
  const x = column * COLUMN_W;
  const shown = (units: Unit[]) => units.slice(0, units.length > MAX_ROWS ? MAX_ROWS - 1 : MAX_ROWS);
  const side = (units: Unit[], cx: number) => (
    <>
      {shown(units).map((unit, row) => (
        <Node key={unit.id} x={cx} row={row} unit={unit} />
      ))}
      {units.length > MAX_ROWS ? <More x={cx} row={MAX_ROWS - 1} k={units.length - MAX_ROWS + 1} /> : null}
    </>
  );
  return (
    <g data-queue={kind}>
      <Head column={column} name={name} occupancy={occupancy} hint={hint} />
      <LaneLink column={column} />
      {shown(lane.queued).map((unit, row) =>
        unit.returned === null ? null : (
          <g key={unit.id} data-return={unit.id}>
            <path d={returnPath(column, row)} fill="none" stroke={linkColor(false)} strokeWidth={1.5} />
            <foreignObject x={x + (QUEUE_X + SLOT_X) / 2 - 10} y={rowY(row) - 1} width={20} height={18} style={{ overflow: "visible" }}>
              <Tip persist tip={unit.returned}>
                <span className="capacity-reason">↩</span>
              </Tip>
            </foreignObject>
          </g>
        ),
      )}
      {side(lane.queued, x + QUEUE_X)}
      {side(lane.running, x + SLOT_X)}
    </g>
  );
}

function HeavyColumn({ heavy }: { heavy: HeavyStatus | null }) {
  if (heavy === null) {
    return (
      <g data-queue="heavy">
        <Head column={0} name="heavy" occupancy="–" hint="no heavy status" />
        <text className="capacity-label" x={(QUEUE_X + SLOT_X) / 2} y={rowY(0)} textAnchor="middle">
          status unavailable
        </text>
      </g>
    );
  }
  const now = Date.now() / 1000;
  const free = Math.max(0, heavy.total - heavy.occupied);
  const slots = heavy.locks.length + free;
  const drawn = slots > MAX_ROWS ? MAX_ROWS - 1 : slots;
  return (
    <g data-queue="heavy">
      <Head column={0} name="heavy" occupancy={`${heavy.occupied} / ${heavy.total}`} hint="slots held / broker capacity" />
      <LaneLink column={0} />
      {heavy.queued > 0 ? (
        <g data-queued={heavy.queued}>
          <More x={QUEUE_X} row={0} k={heavy.queued} />
          <Hit x={QUEUE_X} y={rowY(0)} name={`${heavy.queued} queued`} tip={`${heavy.queued} waiting for a slot`} />
        </g>
      ) : null}
      {Array.from({ length: drawn }, (_, row) => {
        const lock: HeavyStatus["locks"][number] | undefined = heavy.locks[row];
        if (lock === undefined) {
          return <circle key={row} className="capacity-free" data-free="true" cx={SLOT_X} cy={rowY(row)} r={FREE_R} />;
        }
        const label = basename(lock.worktree) || lock.hash;
        return (
          <Node
            key={lock.hash}
            x={SLOT_X}
            row={row}
            unit={{
              id: lock.hash,
              label,
              state: lock.alive ? "running" : "stuck",
              ageS: lock.acquired === null ? null : Math.max(0, now - lock.acquired),
              priority: null,
              returned: null,
            }}
          />
        );
      })}
      {slots > drawn ? <More x={SLOT_X} row={drawn} k={slots - drawn} /> : null}
    </g>
  );
}

function Queues({ snapshot, recent, store, fetcher }: CapacityProps) {
  const { paused, setPaused } = usePause();
  const { heavy, priorities } = useCapacitySources(fetcher);
  const lanes = useMemo(() => buildLanes(snapshot, recent, priorities), [snapshot, recent, priorities]);
  const height = rowY(MAX_ROWS - 1) + ROW_H / 2 + 8;

  /** A job entering travels the lane; one coming back travels its return path. */
  const resolve = (row: OpsTransition): string | null => {
    const kind = kindOfEntity(row.entity_kind);
    if (kind === null) return null;
    if (row.to === "running") {
      const [from, to] = lanePoints(COLUMNS[kind]);
      return octilinearPath(from, to);
    }
    if (row.from !== "running" || row.to !== "queued") return null;
    const index = lanes[kind].queued.findIndex((u) => u.id === row.id);
    return returnPath(COLUMNS[kind], Math.min(Math.max(index, 0), MAX_ROWS - 1));
  };

  return (
    <>
      <div className="capacity-bar">
        <button type="button" className="capacity-pause" aria-pressed={paused} onClick={() => setPaused(!paused)}>
          {paused ? "play" : "pause"}
        </button>
        <StaleBadge stale={isSkeletonStale(snapshot)} />
      </div>
      <svg className="capacity-canvas" viewBox={`0 0 ${COLUMN_W * 3} ${height}`} role="img" aria-label="three queues">
        <HeavyColumn heavy={heavy} />
        <UnitColumn
          kind="verify"
          lane={lanes.verify}
          name="verify"
          occupancy={`${lanes.verify.running.length} running`}
          hint="units take heavy broker slots; verify has no ceiling of its own"
        />
        <UnitColumn
          kind="merge"
          lane={lanes.merge}
          name="merge"
          occupancy={`${lanes.merge.running.length} running`}
          hint="one operation at a time per repository"
        />
        {store === undefined ? null : <CometLayer store={store} resolve={resolve} />}
      </svg>
    </>
  );
}
