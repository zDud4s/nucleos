// The operation room's scene vocabulary, lifted from `camadas.html` v18 (the owner-approved prototype).
// A scene is plain data: the engine draws it, the scene builders (scenes.ts, metro.ts) make it from live data.

export type Tone = "active" | "good" | "done" | "off" | "pending" | "paused" | "danger" | "shadow" | "info";

/**
 * Colour of a tone, one channel per meaning (prototype `TONECOL`), as theme tokens. A `var()` only
 * resolves in CSS, so SVG takes these through `style=`, never through a presentation attribute.
 */
export const TONECOL: Readonly<Record<Tone, string>> = {
  active: "var(--tone-active-fg)",
  good: "var(--tone-active-fg)",
  done: "var(--text-faint)",
  off: "var(--text-faint)",
  pending: "var(--tone-pending-fg)",
  paused: "var(--tone-paused-fg)",
  danger: "var(--tone-danger-fg)",
  shadow: "var(--tone-shadow-fg)",
  info: "var(--tone-info-fg)",
};

/** The outer arc: `{v, steps}` = phases (ticks), `{v}` = a continuous track; `deplete` = a deadline running out. */
export interface Prog {
  v: number;
  steps?: number;
  deplete?: boolean;
}

export interface SNode {
  key: string;
  x: number;
  y: number;
  r: number;
  hue: Tone;
  big?: boolean;
  /** `never` = never observed, `thin` = folded/dropped/skipped, `free` = free slot, `hollow`, `ghost`. */
  style?: string;
  glyph?: string;
  /** Glyph font size override. */
  gs?: number;
  label?: string;
  sub?: string;
  /** Waiting on the owner: the ripple. */
  wait?: boolean;
  prog?: Prog | null;
  /** The fix ladder on the outer arc. */
  fixd?: { v: number; rescue: boolean } | null;
  stalled?: boolean;
  /** Work in progress on the node. */
  busy?: boolean;
  /** Where a click goes (path of the level below); null/absent = nowhere. */
  go?: string[] | null;
  /** An answer option: `[waitKey, optionIndex]`. */
  ans?: [string, number];
  /** A "+k" fold: a click shows them all. */
  unfold?: boolean;
  /** Age opacity, 0.5 to 1. */
  op?: number;
  sel?: boolean;
  title?: string;
  info?: [string, string | number][];
  /** Raw SVG text (the metro's own label lines); replaces label/sub. */
  tx?: string;
}

export interface SEdge {
  key: string;
  a: string | null;
  b: string;
  /** A point to leave from when `a` is null. */
  pa?: { x: number; y: number };
  /** Throughput: the link's width. */
  thr?: number;
  blocked?: boolean;
  cls?: string;
  /** Comet-only link. */
  eph?: boolean;
  evk?: string;
  title?: string;
  o?: number;
}

/** An octilinear metro link. */
export interface SPath {
  key: string;
  pts: [number, number][];
  color?: string;
  /** Fade the start / end of the link. */
  fs?: boolean;
  fe?: boolean;
  dash?: boolean;
  op?: number;
  title?: string;
  evk?: string[] | string;
}

export interface SHead {
  x: number;
  y: number;
  t: string;
  l?: boolean;
}

export interface Scene {
  nodes: SNode[];
  edges: SEdge[];
  paths?: SPath[];
  heads?: SHead[];
  rules?: { x1: number; x2: number; y: number }[];
  /** Raw SVG drawn under the links. */
  raw?: string;
  lvl?: string;
  metro?: boolean;
  focusX?: number;
  focusPad?: number;
  /** Inverse of a metro scene's time warp, for the "older" hint. */
  warpX?: (minutes: number) => number;
  bb?: [number, number, number, number];
  forced?: boolean;
}

/** The numbers every scene shares (prototype `X`, `Y`, `RU`, `FIX_CAP`, `M`). */
export const X = 190;
export const Y = 92;
export const RU = 14;
export const FIX_CAP = 4;
export const M = 60e3;

/** Size = one magnitude per view, sqrt-scaled (area ~ magnitude): R = rmin + k*sqrt(mag), clamped. */
export const rad = (mag: number, rmin: number, k: number, rmax: number): number =>
  Math.min(rmax, rmin + k * Math.sqrt(Math.max(0, mag)));
export const radSys = (mag: number): number => rad(mag, 16, 6.9, 40);

/** Age channel: opacity encodes age only (recent = 1, oldest floor .5). `span` = age at which it bottoms out. */
export const ageOp = (ms: number, span = 90 * M): number =>
  +Math.max(0.5, Math.min(1, 1 - (0.5 * (ms - span * 0.04)) / (span * 0.96))).toFixed(2);

export const esc = (s: unknown): string =>
  String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c] as string);

export const trunc = (t: unknown, k: number): string => {
  const s = String(t ?? "");
  return s.length > k ? s.slice(0, k - 1) + "…" : s;
};

/** Short age: "45s", "12m", "2h 5m". */
export function age(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return s + "s";
  const m = Math.floor(s / 60);
  if (m < 60) return m + "m";
  const h = Math.floor(m / 60);
  return h + "h" + (m % 60 ? " " + (m % 60) + "m" : "");
}

/** The metro's age text: "now" within seconds, else minutes/hours. */
export const ageS = (ms: number): string => {
  const s = Math.floor(ms / 1000);
  return s < 45 ? "now" : s < 3600 ? Math.max(1, Math.round(s / 60)) + "m" : Math.round(s / 3600) + "h";
};
