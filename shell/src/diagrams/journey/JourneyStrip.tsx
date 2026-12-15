// §spec diagramas-vivos D1: the Journey strip. Fixed stages, each live job a token where it is.
import { useMemo } from "react";
import { useRouter } from "@tanstack/react-router";
import { ReactFlow, ReactFlowProvider, type Node, type NodeProps, type NodeTypes } from "@xyflow/react";
// Through the bundle, never a CDN: the window's CSP is `default-src 'self'`.
import "@xyflow/react/dist/style.css";
import { hueFor, linkColor, roundedPath } from "../common/encoding";
import { Waves } from "../common/encoding.tsx";
import { CometLayer } from "../common/Comet";
import { DvRoot, usePause } from "../common/Pause";
import { isSkeletonStale, StaleBadge } from "../common/StaleBadge";
import type { OpsStore } from "../common/opsStore";
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import {
  AWAITING_R,
  AWAITING_SIZE,
  CIRCLE_CY,
  HEIGHT,
  NODE_W,
  WIDTH,
  cometPoints,
  nodePosition,
  pullLinks,
  radiusFor,
  stageLinks,
  type Link,
} from "./layout";
import { buildJourney, formatAge, type Journey, type StageDef, type StageView, type Token } from "./model";
import "./journey.css";

/** Tokens drawn under a stage; the rest become "+k". */
export const MAX_TOKENS = 5;

type LinksData = { journey: Journey; links: Link[]; store?: OpsStore };
type StageData = { view: StageView; onOpen: (stage: StageDef) => void; onOpenToken: OpenToken };
type OpenToken = (token: Token, stage: StageDef) => void;
type AwaitingData = { tokens: Token[]; onOpen: () => void };

function LinksNode({ data }: NodeProps<Node<LinksData>>) {
  return (
    <svg className="journey-links" width={WIDTH} height={HEIGHT} aria-hidden="true">
      {data.links.map((link) => (
        <path
          key={link.key}
          data-link={link.key}
          data-blocked={link.blocked ? "true" : "false"}
          d={roundedPath(link.points)}
          fill="none"
          stroke={linkColor(link.blocked)}
          strokeWidth={1.5}
        />
      ))}
      {data.store === undefined ? null : (
        <CometLayer
          store={data.store}
          resolve={(row: OpsTransition) => {
            const points = cometPoints(data.journey, row);
            return points === null ? null : roundedPath(points);
          }}
        />
      )}
    </svg>
  );
}

function StageNode({ data }: NodeProps<Node<StageData>>) {
  const { view } = data;
  const r = radiusFor(view.count);
  const shown = view.tokens.slice(0, MAX_TOKENS);
  const more = view.count - shown.length;
  const age = view.oldestAgeS === null ? null : formatAge(view.oldestAgeS);
  const name = view.observed ? `${view.def.label}, ${view.count}` : `${view.def.label}, never observed`;
  return (
    <div
      className="journey-stage nodrag nopan"
      data-stage={view.def.id}
      data-observed={view.observed ? "true" : "false"}
    >
      <button
        type="button"
        className="journey-head"
        aria-label={name}
        title={age === null ? name : `${name}, oldest ${age}`}
        onClick={() => data.onOpen(view.def)}
      >
        <svg width={NODE_W} height={CIRCLE_CY * 2} aria-hidden="true">
          <circle className="journey-node" cx={NODE_W / 2} cy={CIRCLE_CY} r={r} />
          {view.observed ? (
            <text className="journey-count" x={NODE_W / 2} y={CIRCLE_CY} textAnchor="middle" dominantBaseline="central">
              {view.count}
            </text>
          ) : null}
        </svg>
        <span className="journey-label">{view.def.label}</span>
        <span className="journey-age">{age ?? " "}</span>
      </button>
      {shown.map((token) => (
        <button
          type="button"
          key={token.id}
          className="journey-token"
          data-token={token.id}
          data-state={token.state}
          aria-label={token.cause === null ? token.label : `${token.label}, ${token.cause}`}
          title={token.ageS === null ? token.label : `${token.label}, ${formatAge(token.ageS)}`}
          onClick={() => data.onOpenToken(token, view.def)}
        >
          <span className="journey-dot" style={{ background: hueFor(token.state) }} />
          {token.cause === null ? null : <span style={{ color: hueFor(token.state) }}>{token.cause}</span>}
        </button>
      ))}
      {more > 0 && shown.length > 0 ? <span className="journey-more">+{more}</span> : null}
    </div>
  );
}

function AwaitingNode({ data }: NodeProps<Node<AwaitingData>>) {
  const n = data.tokens.length;
  const c = AWAITING_SIZE / 2;
  return (
    <button
      type="button"
      className="journey-awaiting nodrag nopan"
      data-awaiting={n}
      aria-label={`awaiting you, ${n}`}
      title={data.tokens.map((t) => t.label).join("\n")}
      onClick={data.onOpen}
    >
      <svg width={AWAITING_SIZE} height={AWAITING_SIZE} aria-hidden="true">
        {n > 0 ? <Waves cx={c} cy={c} r={AWAITING_R} /> : null}
        <circle className="journey-node" cx={c} cy={c} r={AWAITING_R} style={n > 0 ? { stroke: hueFor("waiting") } : undefined} />
        <text className="journey-count journey-count-big" x={c} y={c} textAnchor="middle" dominantBaseline="central">
          {n}
        </text>
      </svg>
      <span className="journey-label">awaiting you</span>
    </button>
  );
}

/** Module scope: xyflow compares these by reference. */
const nodeTypes: NodeTypes = { journeyLinks: LinksNode, journeyStage: StageNode, journeyAwaiting: AwaitingNode };

const fixed = { draggable: false, selectable: false, focusable: false } as const;
const sized = (width: number, height: number) => ({ width, height, measured: { width, height } });

export interface JourneyStripProps {
  snapshot: OpsSnapshot | null;
  /** Transitions after the snapshot, newest last. */
  recent?: readonly OpsTransition[];
  /** The live store, when there is one: only its real events move a comet. */
  store?: OpsStore;
  onOpenStage: (stage: StageDef) => void;
  onOpenAwaiting: () => void;
}

export function JourneyStrip(props: JourneyStripProps) {
  return (
    <DvRoot className="journey">
      <Strip {...props} />
    </DvRoot>
  );
}

function Strip({ snapshot, recent, store, onOpenStage, onOpenAwaiting }: JourneyStripProps) {
  const { paused, setPaused } = usePause();
  const journey = useMemo(() => buildJourney(snapshot, recent), [snapshot, recent]);
  // No router, no run page to open: the token then opens its stage, like anything without one.
  const router = useRouter({ warn: false });
  const onOpenToken: OpenToken = (token, stage) => {
    if (token.state === "waiting") onOpenAwaiting();
    else if (router && token.kind === "run" && Number(token.id) > 0) {
      void router.navigate({ to: "/runs/$runId", params: { runId: token.id } });
    } else onOpenStage(stage);
  };
  const nodes: Node[] = [
    {
      id: "links",
      type: "journeyLinks",
      position: { x: 0, y: 0 },
      zIndex: -1,
      data: { journey, links: [...stageLinks(journey), ...pullLinks(journey)], store },
      ...sized(WIDTH, HEIGHT),
      ...fixed,
    },
    {
      id: "awaiting",
      type: "journeyAwaiting",
      position: { x: (WIDTH - AWAITING_SIZE) / 2, y: 0 },
      data: { tokens: journey.awaiting, onOpen: onOpenAwaiting },
      ...sized(AWAITING_SIZE, AWAITING_SIZE + 18),
      ...fixed,
    },
    ...journey.stages.map((view) => ({
      id: view.def.id,
      type: "journeyStage",
      position: nodePosition(view),
      data: { view, onOpen: onOpenStage, onOpenToken },
      ...sized(NODE_W, 200),
      ...fixed,
    })),
  ];
  return (
    <>
      <div className="journey-bar">
        <button type="button" className="journey-pause" aria-pressed={paused} onClick={() => setPaused(!paused)}>
          {paused ? "play" : "pause"}
        </button>
        <StaleBadge stale={isSkeletonStale(snapshot)} />
      </div>
      <div className="journey-canvas">
        <ReactFlowProvider>
          <ReactFlow
            nodes={nodes}
            edges={[]}
            nodeTypes={nodeTypes}
            fitView
            fitViewOptions={{ padding: 0.05, maxZoom: 1 }}
            minZoom={0.2}
            maxZoom={1.5}
            nodesDraggable={false}
            nodesConnectable={false}
            elementsSelectable={false}
            nodesFocusable={false}
            zoomOnScroll={false}
            preventScrolling={false}
            zoomOnDoubleClick={false}
            deleteKeyCode={null}
          />
        </ReactFlowProvider>
      </div>
    </>
  );
}
