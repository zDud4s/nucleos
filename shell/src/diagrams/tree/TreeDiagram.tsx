import { useState, useSyncExternalStore } from "react";
import { useProjectStates } from "../../data/project-states";
import { composeCost, type TreeCost } from "../../data/trees";
import { Button, ErrorNote } from "../../ui";
import { CometLayer } from "../common/Comet";
import { DvRoot, usePause } from "../common/Pause";
import { deadlineFraction, hueFor, octilinearPath, opacityForAge, SELECTION_CYAN } from "../common/encoding";
import { Glyph, LinkPath, OuterArc, Waves } from "../common/encoding.tsx";
import type { OpsStore } from "../common/opsStore";
import type { OpsTransition } from "../common/opsTypes";
import { entityForTable, useStatesLive } from "../states/useStatesLive";
import { runsByNode, useNodeTree, useRefreshOnSeq, useTreeJob, useTreeJournal } from "./data";
import { axisTicks, eventLayer, isCut, laneStart, METRO, metroLayout, NOW_X, shortAge, type LaneDot, type Placed } from "./metro";
import {
  branchMachine,
  buildTree,
  DEADLINE_MS,
  deadlineOf,
  ladderLine,
  ladderTicks,
  linkBlocked,
  stepWord,
  type LaneEvent,
  type TreeNodeModel,
} from "./model";
import { NodePanel } from "./NodePanel";

const R = 7;
const ARC = 11;

const NODE_EVENTS = new Set(["tree_branch", "tree_node", "work_node"]);

function glyphOf(node: TreeNodeModel): "done" | "failed" | "question" | null {
  if (node.wait === "decision") return "question";
  if (node.state === "done") return "done";
  if (node.state === "cancelled") return "failed";
  return null;
}

function Node({
  item,
  now,
  cost,
  selected,
  onSelect,
}: {
  item: Placed;
  now: number;
  cost: string | null;
  selected: boolean;
  onSelect: () => void;
}) {
  const { node, headX: x, y } = item;
  const glyph = glyphOf(node);
  const word = stepWord(node);
  const live = node.endAt === null;
  // The age of the current step; the root and settled lanes have no step running.
  const age = live && item.parent !== null && node.progressAt !== null ? ` ${shortAge(now - node.progressAt)}` : "";
  const line = [node.label.length > 18 ? `${node.label.slice(0, 17)}…` : node.label, word === "" ? "" : `${word}${age}`]
    .filter(Boolean)
    .join(" · ");
  const hover = [node.ladder && ladderLine(node.ladder), node.waitDetail, cost].filter(Boolean).join(" · ");
  const deadline = node.wait === "decision" ? deadlineOf(node.decision) : null;
  const opacity = opacityForAge(node.endAt === null ? 0 : now - node.endAt, { live, state: node.state });
  return (
    <g
      role="button"
      tabIndex={0}
      aria-label={`Node ${node.label}${node.word === "" ? "" : `: ${node.word}`}`}
      aria-pressed={selected}
      data-node={node.key}
      data-state={node.state}
      data-lane={item.lane}
      opacity={opacity}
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
      {selected ? <circle cx={x} cy={y} r={ARC + 8} fill="none" stroke={SELECTION_CYAN} strokeWidth={1.5} /> : null}
      {glyph === null ? (
        <circle cx={x} cy={y} r={R} fill={hueFor(node.state)} />
      ) : (
        <circle cx={x} cy={y} r={R} fill="none" stroke={hueFor(node.state)} strokeWidth={1.5} />
      )}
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
      {deadline === null ? null : (
        <g data-deadline>
          <OuterArc
            cx={x}
            cy={y}
            r={ARC + 4}
            state={node.state}
            kind="track"
            fraction={deadlineFraction(DEADLINE_MS - (deadline - now), DEADLINE_MS)}
          />
        </g>
      )}
      {glyph === null ? null : <Glyph x={x} y={y} kind={glyph} />}
      <text x={x} y={y + ARC + 11} textAnchor={x > NOW_X - 90 ? "end" : "middle"} fontSize={10} fill="currentColor">
        {line}
      </text>
    </g>
  );
}

/** The lane itself: the fork from the parent, the run to the head, the merge back, the events. */
function Lane({
  item,
  now,
  dots,
  onUnfold,
}: {
  item: Placed;
  now: number;
  dots: Array<LaneDot<LaneEvent & { x: number }>>;
  onUnfold: (key: string) => void;
}) {
  const { node, parent, y, forkX, headX, endX } = item;
  const blocked = linkBlocked(node);
  const start = laneStart(item);
  return (
    <g data-lane-of={node.key}>
      {parent === null ? null : (
        <LinkPath linkKey={`${node.key}:fork`} from={{ x: forkX, y: parent.y }} to={start} blocked={blocked} />
      )}
      <LinkPath linkKey={`${node.key}:lane`} from={start} to={{ x: headX, y }} blocked={blocked} />
      {parent !== null && node.state === "done" ? (
        <g data-merge={node.key}>
          <LinkPath linkKey={`${node.key}:merge`} from={{ x: headX, y }} to={{ x: endX, y: parent.y }} />
          <circle cx={endX} cy={parent.y} r={3} fill={hueFor("done")} />
          <text x={endX} y={parent.y - 8} textAnchor="middle" fontSize={9} fill="currentColor">
            ← {node.label}
          </text>
        </g>
      ) : null}
      {dots.map((dot) =>
        dot.kind === "ring" ? (
          <g
            key={dot.key}
            data-fold={dot.key}
            role="button"
            tabIndex={0}
            aria-label={`${dot.hidden.length} more events`}
            className="cursor-pointer"
            onClick={() => onUnfold(dot.key)}
            onKeyDown={(event) => {
              if (event.key === "Enter" || event.key === " ") {
                event.preventDefault();
                onUnfold(dot.key);
              }
            }}
          >
            <title>{dot.hidden.map((e) => `${e.label} · ${shortAge(now - e.at)}`).join("\n")}</title>
            <circle cx={dot.x} cy={y} r={7} fill="none" stroke="currentColor" strokeWidth={1} />
            <text x={dot.x} y={y + 3} textAnchor="middle" fontSize={8} fill="currentColor">
              {`+${dot.hidden.length}`}
            </text>
          </g>
        ) : (
          <g key={dot.key} data-event>
            <title>{`${dot.event.label} · ${shortAge(now - dot.event.at)}`}</title>
            <circle cx={dot.x} cy={y} r={2.5} fill="currentColor" />
            {dot.label === null ? null : (
              <text x={dot.label.x} y={dot.label.y} textAnchor="middle" fontSize={9} fill="currentColor">
                {dot.label.text}
              </text>
            )}
          </g>
        ),
      )}
    </g>
  );
}

function Axis({ height, cut, now }: { height: number; cut: boolean; now: number }) {
  return (
    <g data-axis fontSize={8} fill="currentColor">
      {axisTicks(now).map((mark) => (
        <g key={mark.label} data-mark={mark.label} opacity={0.45}>
          <line x1={mark.x} x2={mark.x} y1={14} y2={height} stroke="currentColor" strokeWidth={0.25} />
          <text x={mark.x} y={10} textAnchor="middle">
            {mark.label}
          </text>
        </g>
      ))}
      <line x1={NOW_X} x2={NOW_X} y1={14} y2={height} stroke="currentColor" strokeWidth={0.75} opacity={0.6} />
      <text x={NOW_X} y={10} textAnchor="middle" opacity={0.6}>
        now
      </text>
      {cut ? (
        <text x={2} y={10} data-older opacity={0.6}>
          ‹ older
        </text>
      ) : null}
    </g>
  );
}

function PauseToggle() {
  const { paused, setPaused } = usePause();
  return <Button onClick={() => setPaused(!paused)}>{paused ? "Resume motion" : "Pause motion"}</Button>;
}

/** Scrolls a narrow view to the right edge once, so "now" is in sight when it opens. */
function showNow(el: HTMLDivElement | null) {
  if (el && !el.dataset.opened) {
    el.scrollLeft = el.scrollWidth;
    el.dataset.opened = "true";
  }
}

/**
 * The living tree of one job as a time map: each branch a lane, painted by its branch state, on one
 * log time axis ending at "now". Comets fire only for real transition events of a drawn node.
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
  const journal = useTreeJournal(treeId);
  const states = useProjectStates(job.data?.project_id ?? null);
  const live = useStatesLive(job.data?.project_id ?? null);
  const [selected, setSelected] = useState<string | null>(null);
  const [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  const opsSeq = useSyncExternalStore(store.subscribe, () => store.getState().seq);
  useRefreshOnSeq(treeId, job.data?.root_node_id ?? null, opsSeq, journalSeq);

  if (job.isError || nodes.isError) return <ErrorNote>The tree map could not be read.</ErrorNote>;
  if (!job.data?.manifest?.branches || !nodes.data?.nodes) return null;

  const now = Date.now();
  const placed = metroLayout(buildTree(job.data, nodes.data, now), now);
  if (placed.length === 0) return null;
  const root = placed[0];
  const landing = { x: NOW_X + 60, y: root.y };
  const held = job.data.manifest.landing === "held";
  const finished = job.data.state === "finished";
  const width = NOW_X + METRO.right;
  const height = METRO.top + Math.max(...placed.map((p) => p.lane)) * METRO.lane + 36;
  const layer = eventLayer(placed, now, open);
  const unfold = (key: string) => setOpen((prev) => new Set(prev).add(key));
  const cut = placed.some(({ node }) => isCut(node.startAt, now) || node.events.some((e) => isCut(e.at, now)));

  // A transition travels back along the fork, from the node towards its parent.
  const resolve = (row: OpsTransition) => {
    if (!NODE_EVENTS.has(row.entity_kind)) return null;
    const hit = placed.find(({ node }) => node.nodeId === row.id || `${treeId}/${node.branch?.name}` === row.id);
    if (!hit) return null;
    const to = hit.parent ? { x: hit.forkX, y: hit.parent.y } : landing;
    return octilinearPath({ x: hit.headX, y: hit.y }, to);
  };
  // A parked question is in sight without a click; a click adds any other node.
  const shown = placed.map((p) => p.node).filter((n) => n.wait === "decision" || n.key === selected);
  const machine = branchMachine(states.data);
  const entity = machine ? entityForTable(live.data, machine.table) : undefined;
  const runs = runsByNode(journal.data?.entries ?? []);
  const runsOf = (node: TreeNodeModel) => (node.nodeId === null ? undefined : runs.get(node.nodeId));
  // The root's hover is the whole tree's cost; any other node's is its own.
  const hoverCost = (node: TreeNodeModel) => {
    const own = runsOf(node);
    return own === undefined || own.closed === 0 ? null : composeCost({ runs: own.closed, usd: own.usd, unmeasured_runs: 0 });
  };

  return (
    <DvRoot className="flex flex-col gap-2">
      <div className="flex justify-end">
        <PauseToggle />
      </div>
      <div className="overflow-x-auto" ref={showNow}>
        <svg width={width} height={height} role="group" aria-label="Tree map">
          <Axis height={height} cut={cut} now={now} />
          {placed.map((item) => (
            <Lane key={item.node.key} item={item} now={now} dots={layer.get(item.node.key) ?? []} onUnfold={unfold} />
          ))}
          <g data-landing={held ? "held" : "master"}>
            <title>{job.data.feature_branch ?? ""}</title>
            {/* What lies past now is planned, not real, until the job finishes. */}
            <LinkPath linkKey="landing" from={{ x: NOW_X, y: root.y }} to={landing} future={!finished} />
            <circle cx={landing.x} cy={landing.y} r={4} fill={hueFor("neutral")} />
            <text x={landing.x} y={landing.y - 8} textAnchor="middle" fontSize={10} fill="currentColor">
              {held ? "held" : "master"}
            </text>
          </g>
          {placed.map((item) => (
            <Node
              key={item.node.key}
              item={item}
              now={now}
              cost={item === root ? composeCost(cost) : hoverCost(item.node)}
              selected={item.node.key === selected}
              onSelect={() => setSelected(item.node.key === selected ? null : item.node.key)}
            />
          ))}
          <CometLayer store={store} resolve={resolve} />
        </svg>
      </div>
      {shown.map((node) => (
        <NodePanel
          key={node.key}
          node={node}
          runs={runsOf(node)}
          machine={machine}
          observed={entity?.observed ?? null}
          onViewDiff={onViewDiff}
        />
      ))}
    </DvRoot>
  );
}
