import { useId } from "react";
import {
  FUTURE_DASH,
  GLYPHS,
  WORKING_SEGMENT_DEG,
  arcPath,
  dashFor,
  hueFor,
  linkColor,
  octilinearPath,
  plusGlyph,
  tickSegments,
  trackSpan,
  type GlyphKind,
  type Pt,
  type StateKey,
} from "./encoding";

/**
 * A link: octilinear, no arrow, one colour that fades at both ends (the owner's "Fade ends": the
 * fade is in the mask, never in the colour). Neutral unless `blocked`; `future` is the only way
 * to dash it. Thickness is throughput (12).
 */
export function LinkPath({
  from,
  to,
  blocked = false,
  future = false,
  width = 1.5,
  radius = 6,
  linkKey,
}: {
  from: Pt;
  to: Pt;
  blocked?: boolean;
  future?: boolean;
  width?: number;
  radius?: number;
  linkKey?: string;
}) {
  const id = useId();
  const maskId = `dv-fade-${id.replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const gradId = `${maskId}-g`;
  const minX = Math.min(from.x, to.x);
  const maxX = Math.max(from.x, to.x);
  return (
    <g data-link={linkKey} data-blocked={blocked ? "true" : "false"}>
      <defs>
        <linearGradient id={gradId} gradientUnits="userSpaceOnUse" x1={minX} y1={0} x2={maxX} y2={0}>
          <stop offset="0" stopColor="#fff" stopOpacity={0} />
          <stop offset="0.12" stopColor="#fff" stopOpacity={1} />
          <stop offset="0.88" stopColor="#fff" stopOpacity={1} />
          <stop offset="1" stopColor="#fff" stopOpacity={0} />
        </linearGradient>
        <mask id={maskId} maskUnits="userSpaceOnUse" x={minX - 2} y={-1e5} width={maxX - minX + 4} height={2e5}>
          <rect x={minX - 2} y={-1e5} width={maxX - minX + 4} height={2e5} fill={`url(#${gradId})`} />
        </mask>
      </defs>
      <path
        d={octilinearPath(from, to, radius)}
        fill="none"
        stroke={linkColor(blocked)}
        strokeWidth={width}
        strokeLinecap="round"
        strokeDasharray={future ? FUTURE_DASH : undefined}
        mask={`url(#${maskId})`}
      />
    </g>
  );
}

export type Working = "tip" | "segment";

export interface OuterArcProps {
  cx: number;
  cy: number;
  /** Radius of the arc (outside the node circle). */
  r: number;
  state: StateKey;
  /** `ticks`: a segment per phase. `track`: continuous (time, deadline). */
  kind: "ticks" | "track";
  /** ticks: total phases and finished phases. */
  phases?: number;
  done?: number;
  /** The last tick is the rescue step (set apart, thicker). */
  rescue?: boolean;
  /** track: filled fraction 0..1. */
  fraction?: number;
  /**
   * Work is happening inside the node: `tip` when there is a measure (the tip advances because
   * the fraction does), `segment` when there is none (a ~60° piece rotates on the track).
   * Ignored when the state is `stuck`: stuck is orange and frozen.
   */
  working?: Working;
  /** Not real yet (future / option / shadow): the only way to dash the arc. */
  real?: boolean;
  strokeWidth?: number;
}

/** The outer arc: always completeness; the pattern (ticks vs continuous track) says which kind. */
export function OuterArc({
  cx,
  cy,
  r,
  state,
  kind,
  phases = 0,
  done = 0,
  rescue = false,
  fraction = 0,
  working,
  real = true,
  strokeWidth = 3,
}: OuterArcProps) {
  const hue = hueFor(state);
  const dash = dashFor(real);
  const spin = state !== "stuck" && working === "segment";
  const tip = state !== "stuck" && working === "tip";
  return (
    <g data-arc={kind} data-state={state} data-working={state === "stuck" ? undefined : working}>
      {kind === "ticks" ? (
        tickSegments(phases, done, { rescue }).map((seg, i) => (
          <path
            key={i}
            d={arcPath(cx, cy, r, seg.start, seg.end)}
            fill="none"
            stroke={hue}
            strokeOpacity={seg.filled ? 1 : 0.28}
            strokeWidth={seg.rescue ? strokeWidth + 1.5 : strokeWidth}
            strokeDasharray={dash}
            strokeLinecap="butt"
            data-tick={seg.filled ? "filled" : "empty"}
          />
        ))
      ) : (
        <>
          <path
            d={arcPath(cx, cy, r, 0, 360)}
            fill="none"
            stroke={hue}
            strokeOpacity={0.28}
            strokeWidth={strokeWidth}
            strokeDasharray={dash}
            data-track="rail"
          />
          <path
            d={arcPath(cx, cy, r, trackSpan(fraction).start, trackSpan(fraction).end)}
            fill="none"
            stroke={hue}
            strokeWidth={strokeWidth}
            strokeDasharray={dash}
            strokeLinecap="round"
            data-track="fill"
          />
        </>
      )}
      {tip && kind === "track" && fraction > 0 ? (
        <circle
          cx={cx + r * Math.sin((trackSpan(fraction).end * Math.PI) / 180)}
          cy={cy - r * Math.cos((trackSpan(fraction).end * Math.PI) / 180)}
          r={strokeWidth * 0.9}
          fill={hue}
          data-tip="true"
        />
      ) : null}
      {spin ? (
        <path
          className="dv-working-segment"
          d={arcPath(cx, cy, r, 0, WORKING_SEGMENT_DEG)}
          fill="none"
          stroke={hue}
          strokeWidth={strokeWidth + 1}
          strokeLinecap="round"
          style={{ transformBox: "view-box", transformOrigin: `${cx}px ${cy}px` }}
          data-segment="true"
        />
      ) : null}
    </g>
  );
}

/** Waves: the owner is needed. The only attention-seeking motion. */
export function Waves({ cx, cy, r }: { cx: number; cy: number; r: number }) {
  const hue = hueFor("waiting");
  return (
    <g data-waves="true" aria-hidden="true">
      <circle className="dv-wave" cx={cx} cy={cy} r={r} fill="none" stroke={hue} strokeWidth={1.5} />
      <circle className="dv-wave" cx={cx} cy={cy} r={r} fill="none" stroke={hue} strokeWidth={1.5} />
    </g>
  );
}

/** A node glyph: ✓ ✕ ? or "+k". Nothing else may sit inside a node. */
export function Glyph({ x, y, kind, k, size = 12 }: { x: number; y: number; kind: GlyphKind | "plus"; k?: number; size?: number }) {
  const text = kind === "plus" ? plusGlyph(k ?? 0) : GLYPHS[kind];
  return (
    <text x={x} y={y} textAnchor="middle" dominantBaseline="central" fontSize={size} fill="currentColor" data-glyph={text}>
      {text}
    </text>
  );
}
