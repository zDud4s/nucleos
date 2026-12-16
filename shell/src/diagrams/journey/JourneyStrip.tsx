// §spec diagramas-vivos D1: the Journey strip. The stages the data names, each live job a token where it is.
import { useMemo } from "react";
import { useRouter } from "@tanstack/react-router";
import { hueFor, linkColor, roundedPath } from "../common/encoding";
import { Waves } from "../common/encoding.tsx";
import { CometLayer } from "../common/Comet";
import { DvRoot, usePause } from "../common/Pause";
import { isSkeletonStale, StaleBadge } from "../common/StaleBadge";
import type { OpsStore } from "../common/opsStore";
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import { Tip } from "../../ui";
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
} from "./layout";
import { buildJourney, formatAge, type StageDef, type StageId, type StageView, type Token } from "./model";
import "./journey.css";

/** Tokens drawn under a stage; the rest become "+k". */
export const MAX_TOKENS = 5;

type OpenToken = (token: Token, stage: StageDef) => void;

function Stage({ view, onOpen, onOpenToken }: { view: StageView; onOpen: (stage: StageDef) => void; onOpenToken: OpenToken }) {
  const r = radiusFor(view.count);
  const shown = view.tokens.slice(0, MAX_TOKENS);
  const more = view.count - shown.length;
  const age = view.oldestAgeS === null ? null : formatAge(view.oldestAgeS);
  const name = view.observed ? `${view.def.label}, ${view.count}` : `${view.def.label}, never observed`;
  const head = (tipId?: string) => (
    <button type="button" className="journey-head" aria-label={name} aria-describedby={tipId} onClick={() => onOpen(view.def)}>
      <svg width={NODE_W} height={CIRCLE_CY * 2} aria-hidden="true">
        <circle className="journey-node" cx={NODE_W / 2} cy={CIRCLE_CY} r={r} />
        {view.observed ? (
          <text className="journey-count" x={NODE_W / 2} y={CIRCLE_CY} textAnchor="middle" dominantBaseline="central">
            {view.count}
          </text>
        ) : null}
      </svg>
      <span className="journey-label">{view.def.label}</span>
      {view.observed ? null : <span className="journey-age">nunca observado</span>}
    </button>
  );
  return (
    <div
      className="journey-stage"
      style={{ left: nodePosition(view).x, top: nodePosition(view).y }}
      data-stage={view.def.id}
      data-observed={view.observed ? "true" : "false"}
    >
      {age === null ? head() : <Tip tip={`oldest ${age}`}>{({ tipId }) => head(tipId)}</Tip>}
      {shown.map((token) => {
        const chip = (tipId?: string) => (
          <button
            type="button"
            className="journey-token"
            data-token={token.id}
            data-state={token.state}
            aria-label={token.cause === null ? token.label : `${token.label}, ${token.cause}`}
            aria-describedby={tipId}
            onClick={() => onOpenToken(token, view.def)}
          >
            <span className="journey-dot" style={{ background: hueFor(token.state) }} />
            {token.cause === null ? null : <span style={{ color: hueFor(token.state) }}>{token.cause}</span>}
          </button>
        );
        return (
          <Tip key={token.id} tip={token.ageS === null ? token.label : `${token.label}, ${formatAge(token.ageS)}`}>
            {({ tipId }) => chip(tipId)}
          </Tip>
        );
      })}
      {more > 0 && shown.length > 0 ? <span className="journey-more">+{more}</span> : null}
    </div>
  );
}

function Awaiting({ tokens, onOpen }: { tokens: Token[]; onOpen: () => void }) {
  const n = tokens.length;
  const c = AWAITING_SIZE / 2;
  const node = (tipId?: string) => (
    <button type="button" className="journey-awaiting" data-awaiting={n} aria-label={`awaiting you, ${n}`} aria-describedby={tipId} onClick={onOpen}>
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
  return (
    <div className="journey-awaiting-at" style={{ left: (WIDTH - AWAITING_SIZE) / 2 }}>
      {n === 0 ? node() : <Tip tip={tokens.map((t) => t.label).join(", ")}>{({ tipId }) => node(tipId)}</Tip>}
    </div>
  );
}

export interface JourneyStripProps {
  snapshot: OpsSnapshot | null;
  /** Transitions after the snapshot, newest last. */
  recent?: readonly OpsTransition[];
  /** The live store, when there is one: only its real events move a comet. */
  store?: OpsStore;
  onOpenStage: (stage: StageDef) => void;
  /** Takes over what selecting a stage does; without it the stage opens through `onOpenStage`. */
  onSelectStage?: (stageId: StageId) => void;
  onOpenAwaiting: () => void;
}

export function JourneyStrip(props: JourneyStripProps) {
  return (
    <DvRoot className="journey">
      <Strip {...props} />
    </DvRoot>
  );
}

function Strip({ snapshot, recent, store, onOpenStage, onSelectStage, onOpenAwaiting }: JourneyStripProps) {
  const { paused, setPaused } = usePause();
  const journey = useMemo(() => buildJourney(snapshot, recent), [snapshot, recent]);
  // No router, no run page to open: the token then opens its stage, like anything without one.
  const router = useRouter({ warn: false });
  const openStage = (stage: StageDef) => (onSelectStage ? onSelectStage(stage.id) : onOpenStage(stage));
  const onOpenToken: OpenToken = (token, stage) => {
    if (token.state === "waiting") onOpenAwaiting();
    else if (router && token.kind === "run" && Number(token.id) > 0) {
      void router.navigate({ to: "/runs/$runId", params: { runId: token.id } });
    } else openStage(stage);
  };
  return (
    <>
      <div className="journey-bar">
        <button type="button" className="journey-pause" aria-pressed={paused} onClick={() => setPaused(!paused)}>
          {paused ? "play" : "pause"}
        </button>
        <StaleBadge stale={isSkeletonStale(snapshot)} />
      </div>
      <div className="journey-canvas">
        <div style={{ position: "relative", width: WIDTH, height: HEIGHT }}>
          <svg className="journey-links" width={WIDTH} height={HEIGHT} aria-hidden="true">
            {[...stageLinks(journey), ...pullLinks(journey)].map((link) => (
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
            {store === undefined ? null : (
              <CometLayer
                store={store}
                resolve={(row: OpsTransition) => {
                  const points = cometPoints(journey, row);
                  return points === null ? null : roundedPath(points);
                }}
              />
            )}
          </svg>
          <Awaiting tokens={journey.awaiting} onOpen={onOpenAwaiting} />
          {journey.stages.map((view) => (
            <Stage key={view.def.id} view={view} onOpen={openStage} onOpenToken={onOpenToken} />
          ))}
        </div>
      </div>
    </>
  );
}
