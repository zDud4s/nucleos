/**
 * The blocking graph itself: x is order (item, what it holds, what queues behind), y is parallel.
 * Size is one magnitude, how much an item unblocks. Text is labels; values are on hover.
 */
import { Handle, Position, ReactFlow, type Edge, type EdgeProps, type Node, type NodeProps } from "@xyflow/react";
import "@xyflow/react/dist/style.css";

import { LinkPath, Waves, hueFor, SELECTION_CYAN } from "../../diagrams/common";
import { Tip } from "../../ui";
import { place, type BlockingRow } from "./blockingModel";

const COL_W = 200;
const LANE_H = 68;
const NODE_W = 168;
const CX = NODE_W / 2;
const CY = 18;

export const radiusFor = (unblocks: number): number => 7 + 2 * Math.min(unblocks, 4);

type DotData = {
  label: string;
  tip: string;
  radius: number;
  /** Set on waiting items only: they ask for the owner (waves) and can be picked. */
  item?: { selected: boolean; unblocks: number; onSelect: () => void };
};

function Dot({ data }: NodeProps<Node<DotData>>) {
  const { label, tip, radius, item } = data;
  const port = { top: CY, opacity: 0, pointerEvents: "none" as const };
  const drawing = (
    <>
      <svg width={NODE_W} height={CY * 2} aria-hidden="true" overflow="visible">
        {item && <Waves cx={CX} cy={CY} r={radius} />}
        <circle cx={CX} cy={CY} r={radius} fill={hueFor(item ? "waiting" : "neutral")} />
        {item?.selected && <circle data-selected="true" cx={CX} cy={CY} r={radius + 4} fill="none" stroke={SELECTION_CYAN} strokeWidth={1.5} />}
      </svg>
      <span className="blocking-label">{label}</span>
    </>
  );
  return (
    <div className="blocking-node nopan">
      <Handle type="target" position={Position.Left} isConnectable={false} style={{ ...port, left: CX - radius }} />
      <Tip tip={tip}>
        {({ tipId }) =>
          item ? (
            <button type="button" className="blocking-dot" aria-pressed={item.selected} aria-describedby={tipId} onClick={item.onSelect}>
              {drawing}
            </button>
          ) : (
            <span className="blocking-dot" tabIndex={0} aria-describedby={tipId}>
              {drawing}
            </span>
          )
        }
      </Tip>
      <Handle type="source" position={Position.Right} isConnectable={false} style={{ ...port, left: CX + radius, right: "auto" }} />
    </div>
  );
}

function Link({ sourceX, sourceY, targetX, targetY, data }: EdgeProps<Edge<{ blocked: boolean }>>) {
  return <LinkPath from={{ x: sourceX, y: sourceY }} to={{ x: targetX, y: targetY }} blocked={data?.blocked ?? false} />;
}

const NODE_TYPES = { dot: Dot };
const EDGE_TYPES = { link: Link };

export function BlockingGraph({ rows, selected, onSelect }: { rows: BlockingRow[]; selected: string; onSelect: (key: string) => void }) {
  const { nodes: placed, lanes, cols } = place(rows);
  const at = new Map(placed.map((p) => [p.id, p]));

  const node = (id: string, data: DotData): Node<DotData> => {
    const { col, lane } = at.get(id)!;
    const handle = (type: "source" | "target", x: number) => ({ type, position: type === "source" ? Position.Right : Position.Left, x, y: CY, width: 1, height: 1 });
    return {
      id,
      type: "dot",
      data,
      position: { x: col * COL_W, y: lane * LANE_H },
      width: NODE_W,
      height: LANE_H,
      measured: { width: NODE_W, height: LANE_H },
      handles: [handle("target", CX - data.radius), handle("source", CX + data.radius)],
      draggable: false,
    };
  };

  const nodes: Node<DotData>[] = [];
  const edges: Edge<{ blocked: boolean }>[] = [];
  for (const row of rows) {
    const unblocks = row.blocked.length;
    nodes.push(
      node(row.key, {
        label: row.item.title,
        tip: `${row.item.title} · waiting since ${row.item.since} · unblocks ${unblocks}`,
        radius: radiusFor(unblocks),
        item: { selected: row.key === selected, unblocks, onSelect: () => onSelect(row.key) },
      }),
    );
    for (const b of row.blocked) {
      nodes.push(node(b.id, { label: b.label, tip: b.tip, radius: 7 }));
      // Red where the item itself holds it; queuing behind another tree is a neutral dependency.
      edges.push({ id: b.id, type: "link", source: b.parent ?? row.key, target: b.id, data: { blocked: b.kind !== "after" } });
    }
  }

  return (
    <div className="blocking-scroll">
      <div style={{ width: cols * COL_W, height: lanes * LANE_H }}>
        <ReactFlow
          nodes={nodes}
          edges={edges}
          nodeTypes={NODE_TYPES}
          edgeTypes={EDGE_TYPES}
          nodesDraggable={false}
          nodesConnectable={false}
          nodesFocusable={false}
          edgesFocusable={false}
          panOnDrag={false}
          zoomOnScroll={false}
          zoomOnPinch={false}
          zoomOnDoubleClick={false}
          preventScrolling={false}
        />
      </div>
    </div>
  );
}
