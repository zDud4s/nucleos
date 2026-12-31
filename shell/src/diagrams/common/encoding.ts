/**
 * The visual encoding of the living diagrams (the "diagramas vivos" design spec, §0.1).
 *
 * One channel, one meaning. Everything here is a pure function or a constant so a view never
 * invents a style: hue = state, opacity = age, arc = completeness, dash = not real yet,
 * orange = stuck, link colour = blockage.
 */

/** This exact cyan is the selection ring's (DESIGN.md). `waiting` is cyan too (asks you), in its own shade. */
export const SELECTION_CYAN = "#4fd1e0";

export type StateKey = "running" | "waiting" | "red" | "stuck" | "done" | "cancelled" | "shadow" | "neutral";

/** State -> hue. The only place a state gets a colour. No entry may be {@link SELECTION_CYAN}. */
export const STATE_HUE: Readonly<Record<StateKey, string>> = {
  running: "#6c9cf0",
  waiting: "#2fb9cc",
  red: "#e5675f",
  stuck: "#f08a3c",
  done: "#5fc58a",
  cancelled: "#8b919b",
  shadow: "#a597c9",
  neutral: "#8b919b",
};

/** The dashed "option" outline (not a state): the `waiting` cyan. */
export const OPTION_HUE = STATE_HUE.waiting;
/** The one colour a blocked link takes; an unblocked link is {@link LINK_NEUTRAL}. */
export const LINK_BLOCKED = STATE_HUE.red;
export const LINK_NEUTRAL = "#6b717c";

export function hueFor(state: StateKey): string {
  return STATE_HUE[state];
}

/** Link colour: neutral unless blocked (13). */
export function linkColor(blocked: boolean): string {
  return blocked ? LINK_BLOCKED : LINK_NEUTRAL;
}

/** Never below this: at 0.35 the past vanished into the dark background (owner decision). */
export const MIN_OPACITY = 0.5;

/** States that always render at full opacity, whatever their age: alive or asking for the owner. */
export const ALWAYS_FULL: ReadonlySet<StateKey> = new Set<StateKey>(["running", "waiting"]);

/**
 * The single opacity function (age, 14): 1 when fresh, easing to {@link MIN_OPACITY} on the log
 * time scale. `live` (running now) and waiting items are always 1.
 */
export function opacityForAge(ageMs: number, opts: { live?: boolean; state?: StateKey } = {}): number {
  if (opts.live === true || (opts.state !== undefined && ALWAYS_FULL.has(opts.state))) return 1;
  const t = logPosition(ageMs);
  return 1 - (1 - MIN_OPACITY) * t;
}

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** The marks that make the compression readable: 1m · 10m · 1h · 1d. */
export const TIME_MARKS: ReadonlyArray<{ label: string; ms: number }> = [
  { label: "1m", ms: MINUTE },
  { label: "10m", ms: 10 * MINUTE },
  { label: "1h", ms: HOUR },
  { label: "1d", ms: DAY },
];

const SCALE_UNIT = 10_000;
const SCALE_SPAN = DAY;

/**
 * Age -> 0..1 on a logarithmic scale (0 = now, 1 = a day or older). Monotonic, so order is always
 * preserved; the recent is spread out, the old compressed. Time is never linear (owner decision).
 */
export function logPosition(ageMs: number): number {
  const age = Number.isFinite(ageMs) ? Math.max(0, ageMs) : 0;
  const t = Math.log1p(age / SCALE_UNIT) / Math.log1p(SCALE_SPAN / SCALE_UNIT);
  return Math.min(1, t);
}

/** x for an age on a lane of `width` px: now is at the right edge, nothing lies past it. */
export function timeX(ageMs: number, width: number): number {
  return width * (1 - logPosition(ageMs));
}

/** The marks with their x positions on a lane of `width` px. */
export function timeMarks(width: number): Array<{ label: string; x: number }> {
  return TIME_MARKS.map((mark) => ({ label: mark.label, x: timeX(mark.ms, width) }));
}

export interface Pt {
  x: number;
  y: number;
}

/**
 * The corner points of an octilinear link from `a` to `b` (left to right): horizontal run, a 45°
 * diagonal that absorbs the whole height change, horizontal run. When there is less width than
 * height the diagonal takes all the width and a vertical finishes the drop.
 */
export function octilinearVertices(a: Pt, b: Pt): Pt[] {
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  const rise = Math.abs(dy);
  if (rise === 0 || dx === 0) return [a, b];
  // A back edge (dx < 0) is the same shape mirrored.
  const sx = Math.sign(dx);
  const width = Math.abs(dx);
  if (width >= rise) {
    const run = (width - rise) / 2;
    return dedupe([a, { x: a.x + sx * run, y: a.y }, { x: a.x + sx * (run + rise), y: b.y }, b]);
  }
  return dedupe([a, { x: b.x, y: a.y + Math.sign(dy) * width }, b]);
}

function dedupe(points: Pt[]): Pt[] {
  return points.filter((p, i) => i === 0 || p.x !== points[i - 1].x || p.y !== points[i - 1].y);
}

/** A polyline as an SVG path with slightly rounded corners (radius clamped to half the shorter leg). */
export function roundedPath(points: Pt[], radius = 6): string {
  if (points.length === 0) return "";
  const f = (n: number) => String(Math.round(n * 100) / 100);
  let d = `M${f(points[0].x)} ${f(points[0].y)}`;
  for (let i = 1; i < points.length - 1; i++) {
    const prev = points[i - 1];
    const here = points[i];
    const next = points[i + 1];
    const lenIn = Math.hypot(here.x - prev.x, here.y - prev.y);
    const lenOut = Math.hypot(next.x - here.x, next.y - here.y);
    const r = Math.min(radius, lenIn / 2, lenOut / 2);
    const inP = { x: here.x - ((here.x - prev.x) / lenIn) * r, y: here.y - ((here.y - prev.y) / lenIn) * r };
    const outP = { x: here.x + ((next.x - here.x) / lenOut) * r, y: here.y + ((next.y - here.y) / lenOut) * r };
    d += ` L${f(inP.x)} ${f(inP.y)} Q${f(here.x)} ${f(here.y)} ${f(outP.x)} ${f(outP.y)}`;
  }
  const last = points[points.length - 1];
  if (points.length > 1) d += ` L${f(last.x)} ${f(last.y)}`;
  return d;
}

/** The octilinear link path between two points. No arrow: direction comes from position. */
export function octilinearPath(a: Pt, b: Pt, radius = 6): string {
  return roundedPath(octilinearVertices(a, b), radius);
}

/** True when every segment of the polyline is horizontal, vertical or a 45° diagonal. */
export function isOctilinear(points: Pt[]): boolean {
  for (let i = 1; i < points.length; i++) {
    const dx = Math.abs(points[i].x - points[i - 1].x);
    const dy = Math.abs(points[i].y - points[i - 1].y);
    if (dx !== 0 && dy !== 0 && Math.abs(dx - dy) > 1e-9) return false;
  }
  return true;
}

/* ---- arcs ---- */

/** Degrees clockwise from 12 o'clock to a point on a circle. */
export function polar(cx: number, cy: number, r: number, deg: number): Pt {
  const rad = ((deg - 90) * Math.PI) / 180;
  return { x: cx + r * Math.cos(rad), y: cy + r * Math.sin(rad) };
}

/** An SVG arc path from `start` to `end` degrees (clockwise from the top). A full turn is split in two. */
export function arcPath(cx: number, cy: number, r: number, start: number, end: number): string {
  const span = Math.max(0, Math.min(360, end - start));
  if (span === 0) return "";
  const f = (n: number) => String(Math.round(n * 100) / 100);
  if (span >= 360) {
    const mid = polar(cx, cy, r, start + 180);
    const a = polar(cx, cy, r, start);
    return `M${f(a.x)} ${f(a.y)} A${r} ${r} 0 1 1 ${f(mid.x)} ${f(mid.y)} A${r} ${r} 0 1 1 ${f(a.x)} ${f(a.y)}`;
  }
  const a = polar(cx, cy, r, start);
  const b = polar(cx, cy, r, start + span);
  return `M${f(a.x)} ${f(a.y)} A${r} ${r} 0 ${span > 180 ? 1 : 0} 1 ${f(b.x)} ${f(b.y)}`;
}

export interface TickSegment {
  start: number;
  end: number;
  filled: boolean;
  /** The rescue tick: separated by a larger gap and drawn thicker. */
  rescue: boolean;
}

export const TICK_GAP_DEG = 8;
export const RESCUE_GAP_DEG = 20;

/**
 * Ticks for a phased arc (gate step k/n, fix ladder): one segment per phase, `done` of them filled.
 * With `rescue` the last of the `phases` is the rescue tick, set apart by a bigger gap.
 */
export function tickSegments(phases: number, done: number, opts: { rescue?: boolean } = {}): TickSegment[] {
  const n = Math.max(0, Math.floor(phases));
  if (n === 0) return [];
  const rescue = opts.rescue === true && n > 1;
  const gaps = Array.from({ length: n }, (_, i) => (rescue && i === n - 1 ? RESCUE_GAP_DEG : TICK_GAP_DEG));
  const free = 360 - gaps.reduce((a, b) => a + b, 0);
  const each = free / n;
  const out: TickSegment[] = [];
  let cursor = gaps[0] / 2;
  for (let i = 0; i < n; i++) {
    out.push({ start: cursor, end: cursor + each, filled: i < done, rescue: rescue && i === n - 1 });
    cursor += each + (gaps[i + 1] ?? 0);
  }
  return out;
}

/** The filled span (degrees) of a continuous track at `fraction` 0..1. */
export function trackSpan(fraction: number): { start: number; end: number } {
  const f = Number.isFinite(fraction) ? Math.min(1, Math.max(0, fraction)) : 0;
  return { start: 0, end: 360 * f };
}

/** A deadline track empties: the remaining fraction is drawn, so it does not read as progress. */
export function deadlineFraction(elapsedMs: number, totalMs: number): number {
  if (!(totalMs > 0)) return 0;
  return Math.min(1, Math.max(0, 1 - elapsedMs / totalMs));
}

/** Length of the rotating segment when work has no measure. */
export const WORKING_SEGMENT_DEG = 60;

/* ---- glyphs ---- */

export const GLYPHS = { done: "✓", failed: "✕", question: "?" } as const;
export type GlyphKind = keyof typeof GLYPHS;

/** The "+k" grouping glyph. */
export function plusGlyph(k: number): string {
  return `+${Math.max(0, Math.floor(k))}`;
}

/** True for the only glyphs allowed on a node: ✓ ✕ ? +k. */
export function isAllowedGlyph(text: string): boolean {
  return text === "✓" || text === "✕" || text === "?" || /^\+\d+$/.test(text);
}

/* ---- dash ---- */

/** The only dash pattern: future steps, options, shadow. Nothing else may be dashed. */
export const FUTURE_DASH = "3 3";

/** Whether the outline is dashed: `real === false` (future/option/shadow) only. */
export function dashFor(real: boolean): string | undefined {
  return real ? undefined : FUTURE_DASH;
}

/** State of a running item that has made no progress for too long counts as stuck. */
export function effectiveState(state: StateKey, opts: { stuck?: boolean } = {}): StateKey {
  return opts.stuck === true && state === "running" ? "stuck" : state;
}
