import {
  Handle,
  Position,
  ReactFlow,
  type Edge,
  type EdgeProps,
  type Node,
  type NodeProps,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import { SELECTION_CYAN, dashFor, hueFor } from "../common/encoding";
import { Glyph, LinkPath, OuterArc, Waves } from "../common/encoding.tsx";
import { NODE_H, NODE_W, type Diagram, type DiagramNode } from "./model";

const BOX = 40;
const C = BOX / 2;
const R = 11;
const HANDLE_X = NODE_W / 2 - R - 4;

type DvNode = Node<{ node: DiagramNode; selected: boolean }, "dv">;
type DvEdge = Edge<{ future: boolean; blocked: boolean }, "dv">;

function TreeNodeMark({ data }: NodeProps<DvNode>) {
  const { node, selected } = data;
  const glyph =
    node.hue === "done" ? "done" : node.hue === "red" ? "failed" : node.hue === "waiting" ? "question" : null;
  const ticks = node.ladder?.ticks ?? null;
  return (
    <div className="flex flex-col items-center text-center" style={{ width: NODE_W, height: NODE_H }}>
      <Handle type="target" position={Position.Left} style={{ left: HANDLE_X, top: C, opacity: 0 }} />
      <button
        type="button"
        aria-label={`${node.name}: ${node.word}`}
        aria-pressed={selected}
        data-hue={node.hue}
        data-role={node.role}
        style={{ width: BOX, height: BOX }}
      >
        <svg width={BOX} height={BOX} viewBox={`0 0 ${BOX} ${BOX}`} overflow="visible" aria-hidden="true">
          {selected ? <circle cx={C} cy={C} r={19} fill="none" stroke={SELECTION_CYAN} strokeWidth={1.5} /> : null}
          {node.waits.some((wait) => wait.kind === "decision") ? <Waves cx={C} cy={C} r={R + 2} /> : null}
          <circle
            cx={C}
            cy={C}
            r={R}
            fill="none"
            stroke={hueFor(node.hue)}
            strokeWidth={2}
            strokeDasharray={dashFor(!node.future)}
          />
          {ticks !== null ? (
            <OuterArc cx={C} cy={C} r={15} state={node.hue} kind="ticks" phases={ticks} done={ticks} rescue />
          ) : node.hue === "running" ? (
            <OuterArc cx={C} cy={C} r={15} state={node.hue} kind="track" working="segment" />
          ) : null}
          {glyph === null ? null : (
            <g style={{ color: hueFor(node.hue) }}>
              <Glyph x={C} y={C} kind={glyph} />
            </g>
          )}
        </svg>
      </button>
      <span className="w-full truncate font-mono text-xs" title={node.name}>
        {node.name}
      </span>
      <span className="text-xs text-text-faint">{node.word}</span>
      <Handle type="source" position={Position.Right} style={{ right: HANDLE_X, top: C, opacity: 0 }} />
    </div>
  );
}

function MergeLink({ id, sourceX, sourceY, targetX, targetY, data }: EdgeProps<DvEdge>) {
  return (
    <LinkPath
      linkKey={id}
      from={{ x: sourceX, y: sourceY }}
      to={{ x: targetX, y: targetY }}
      future={data?.future}
      blocked={data?.blocked}
    />
  );
}

const nodeTypes = { dv: TreeNodeMark };
const edgeTypes = { dv: MergeLink };

export function TreeCanvas({
  diagram,
  selected,
  onSelect,
}: {
  diagram: Diagram;
  selected: string | null;
  onSelect: (id: string) => void;
}) {
  const nodes: DvNode[] = diagram.nodes.map((node) => ({
    id: node.id,
    type: "dv",
    position: { x: node.x, y: node.y },
    width: NODE_W,
    height: NODE_H,
    handles: [
      { type: "target", position: Position.Left, x: HANDLE_X, y: C, width: 1, height: 1 },
      { type: "source", position: Position.Right, x: NODE_W - HANDLE_X, y: C, width: 1, height: 1 },
    ],
    data: { node, selected: node.id === selected },
  }));
  const edges: DvEdge[] = diagram.links.map((link) => ({
    id: link.id,
    type: "dv",
    source: link.from,
    target: link.to,
    data: { future: link.future, blocked: link.blocked },
  }));

  return (
    <div style={{ width: "100%", height: Math.min(560, diagram.height + 40) }}>
      <ReactFlow
        nodes={nodes}
        edges={edges}
        nodeTypes={nodeTypes}
        edgeTypes={edgeTypes}
        onNodeClick={(_, node) => onSelect(node.id)}
        nodesDraggable={false}
        nodesConnectable={false}
        nodesFocusable={false}
        edgesFocusable={false}
        zoomOnScroll={false}
        preventScrolling={false}
        fitView
        fitViewOptions={{ maxZoom: 1 }}
        proOptions={{ hideAttribution: false }}
      />
    </div>
  );
}
