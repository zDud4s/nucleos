import { useState, useSyncExternalStore } from "react";
import { useProjectStates } from "../../data/project-states";
import { composeCost, type TreeCost } from "../../data/trees";
import { Button, ErrorNote } from "../../ui";
import { CometLayer } from "../common/Comet";
import { DvRoot, usePause } from "../common/Pause";
import { hueFor, octilinearPath, SELECTION_CYAN } from "../common/encoding";
import { Glyph, LinkPath, OuterArc, Waves } from "../common/encoding.tsx";
import type { OpsStore } from "../common/opsStore";
import type { OpsTransition } from "../common/opsTypes";
import { useNodeTree, useRefreshOnSeq, useTreeJob } from "./data";
import { branchMachine, buildTree, ladderLine, ladderTicks, layout, linkBlocked, type TreeNodeModel } from "./model";
import { NodePanel } from "./NodePanel";

const COL = 130;
const ROW = 68;
const R = 12;
const ARC = 17;

const NODE_EVENTS = new Set(["tree_branch", "tree_node", "work_node"]);

function glyphOf(node: TreeNodeModel): "done" | "failed" | "question" | null {
  if (node.wait === "decision") return "question";
  if (node.state === "done") return "done";
  if (node.state === "cancelled") return "failed";
  return null;
}

function Node({
  node,
  x,
  y,
  cost,
  selected,
  onSelect,
}: {
  node: TreeNodeModel;
  x: number;
  y: number;
  cost: string | null;
  selected: boolean;
  onSelect: () => void;
}) {
  const glyph = glyphOf(node);
  const hover = [node.ladder && ladderLine(node.ladder), node.waitDetail, cost].filter(Boolean).join(" · ");
  return (
    <g
      role="button"
      tabIndex={0}
      aria-label={`Node ${node.label}${node.word === "" ? "" : `: ${node.word}`}`}
      aria-pressed={selected}
      data-node={node.key}
      data-state={node.state}
      className="cursor-pointer"
      onClick={onSelect}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          onSelect();
        }
      }}
    >
      {hover === "" ? null : <title>{hover}</title>}
      {node.wait === "decision" ? <Waves cx={x} cy={y} r={ARC} /> : null}
      {selected ? <circle cx={x} cy={y} r={ARC + 5} fill="none" stroke={SELECTION_CYAN} strokeWidth={1.5} /> : null}
      <circle cx={x} cy={y} r={R} fill={hueFor(node.state)} fillOpacity={glyph === null ? 1 : 0.25} />
      {node.ladder !== null ? (
        <OuterArc
          cx={x}
          cy={y}
          r={ARC}
          state={node.state}
          kind="ticks"
          rescue
          {...ladderTicks(node.ladder)}
          working={node.working ? "segment" : undefined}
        />
      ) : node.working ? (
        <OuterArc cx={x} cy={y} r={ARC} state={node.state} kind="track" working="segment" />
      ) : null}
      {glyph === null ? null : <Glyph x={x} y={y} kind={glyph} />}
      <text x={x} y={y + ARC + 12} textAnchor="middle" fontSize={11} fill="currentColor">
        {node.label.length > 18 ? `${node.label.slice(0, 17)}…` : node.label}
      </text>
      <text x={x} y={y + ARC + 24} textAnchor="middle" fontSize={10} fill="currentColor" opacity={0.7}>
        {node.word}
      </text>
    </g>
  );
}

function PauseToggle() {
  const { paused, setPaused } = usePause();
  return <Button onClick={() => setPaused(!paused)}>{paused ? "Resume motion" : "Pause motion"}</Button>;
}

/**
 * The living tree of one job: hierarchy left to right from the landing target, each node painted by
 * its branch. Comets fire only for real transition events of a drawn node.
 */
export function TreeDiagram({
  treeId,
  cost,
  store,
  onViewDiff,
  journalSeq = 0,
}: {
  treeId: string;
  cost: TreeCost;
  /** The page's one live stream, shared by every tree on it. */
  store: OpsStore;
  onViewDiff: (branch: string) => void;
  /** Highest `tree_journal` seq the page has read for this tree. */
  journalSeq?: number;
}) {
  const job = useTreeJob(treeId);
  const nodes = useNodeTree(job.data?.root_node_id ?? null);
  const states = useProjectStates(job.data?.project_id ?? null);
  const [selected, setSelected] = useState<string | null>(null);
  const opsSeq = useSyncExternalStore(store.subscribe, () => store.getState().seq);
  useRefreshOnSeq(treeId, job.data?.root_node_id ?? null, opsSeq, journalSeq);

  if (job.isError || nodes.isError) return <ErrorNote>The tree map could not be read.</ErrorNote>;
  if (!job.data?.manifest?.branches || !nodes.data?.nodes) return null;

  const placed = layout(buildTree(job.data, nodes.data));
  if (placed.length === 0) return null;
  // Column 0 is the landing target; the root sits in column 1.
  const at = new Map(placed.map((p) => [p.node.key, { x: 60 + (p.col + 1) * COL, y: 30 + p.row * ROW }]));
  const root = placed.find((p) => p.col === 0) as (typeof placed)[number];
  const rootAt = at.get(root.node.key) as { x: number; y: number };
  const target = { x: 60, y: rootAt.y };
  const held = job.data.manifest.landing === "held";
  const width = 120 + (Math.max(...placed.map((p) => p.col)) + 1) * COL;
  const height = 70 + Math.max(...placed.map((p) => p.row)) * ROW;

  const edge = (node: TreeNodeModel) => {
    const to = at.get(node.key);
    const from = node.parentKey === null ? target : at.get(node.parentKey);
    return from && to ? { from, to } : null;
  };
  // A transition travels the merge edge, from the node towards its parent.
  const resolve = (row: OpsTransition) => {
    if (!NODE_EVENTS.has(row.entity_kind)) return null;
    const hit = placed.find(({ node }) => node.nodeId === row.id || `${treeId}/${node.branch?.name}` === row.id);
    const ends = hit ? edge(hit.node) : null;
    return ends ? octilinearPath(ends.to, ends.from) : null;
  };
  const current = placed.find((p) => p.node.key === selected)?.node ?? null;

  return (
    <DvRoot className="flex flex-col gap-2">
      <div className="flex justify-end">
        <PauseToggle />
      </div>
      <div className="overflow-x-auto">
        <svg width={width} height={height} role="group" aria-label="Tree map">
          {placed.map(({ node }) => {
            const ends = edge(node);
            return ends ? (
              <LinkPath key={node.key} linkKey={node.key} {...ends} blocked={linkBlocked(node)} />
            ) : null;
          })}
          <g data-landing={held ? "held" : "master"}>
            <title>{job.data.feature_branch ?? ""}</title>
            <circle cx={target.x} cy={target.y} r={6} fill={hueFor("neutral")} />
            <text x={target.x} y={target.y + 22} textAnchor="middle" fontSize={11} fill="currentColor">
              {held ? "held" : "master"}
            </text>
          </g>
          {placed.map(({ node }) => (
            <Node
              key={node.key}
              node={node}
              {...(at.get(node.key) as { x: number; y: number })}
              cost={node.key === root.node.key ? composeCost(cost) : null}
              selected={node.key === selected}
              onSelect={() => setSelected(node.key === selected ? null : node.key)}
            />
          ))}
          <CometLayer store={store} resolve={resolve} />
        </svg>
      </div>
      {current === null ? null : (
        <NodePanel node={current} machine={branchMachine(states.data)} onViewDiff={onViewDiff} />
      )}
    </DvRoot>
  );
}
