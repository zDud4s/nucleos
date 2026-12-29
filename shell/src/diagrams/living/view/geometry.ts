// The logo's own geometry, one uniform scale: nothing here is ever stretched.
import { D, lerp, type Point } from "./base";

/* Measured on the 1024 viewBox: centre (511.6, 509.7), corner nodes on a circle of 310, node disc 50.4,
   core hexagon 98.1 with a hole of 65.8, edge stroke 11.9 with a hot line of 7.4, inner fill hexagon 292. */
export const LOGO = { node: 50.4 / 310, core: 98.14 / 310, hole: 65.77 / 310, body: 11.87 / 310, hot: 7.44 / 310, fill: 292 / 310 };

/** The scale and centre of the logo on this surface. */
export interface Geo {
  R: number;
  cx: number;
  cy: number;
  core: number;
  nr: number;
  u: number;
}
export const newGeo = (): Geo => ({ R: 300, cx: 700, cy: 450, core: 95, nr: 49, u: 1 });

export const sx = (g: Geo, x: number) => g.cx + x;
export const sy = (g: Geo, y: number) => g.cy + y;
export const toScreen = (g: Geo, pts: readonly Point[]): Point[] => pts.map((p) => [g.cx + p[0], g.cy + p[1]]);

const hexh = (th: number) => Math.cos(30 * D) / Math.cos((((th / D - 30) % 60) + 60) % 60 * D - 30 * D);

/** Corner k: 0 bottom, 1 lower left, 2 upper left, 3 top, 4 upper right, 5 lower right. */
export const cornerPt = (g: Geo, k: number): Point => [g.R * Math.cos((90 + 60 * k) * D), g.R * Math.sin((90 + 60 * k) * D)];
export const CORNERS: Record<number, number[]> = { 0: [], 1: [3], 2: [2, 5], 3: [3, 5, 1], 4: [2, 4, 5, 1], 5: [3, 4, 5, 1, 2], 6: [3, 4, 5, 0, 1, 2] };

/** The corners of a hexagon of radius `r` round the centre, on screen. */
export const hexVerts = (g: Geo, r: number): Point[] =>
  Array.from({ length: 6 }, (_, i) => [g.cx + Math.cos((90 + 60 * i) * D) * r, g.cy + Math.sin((90 + 60 * i) * D) * r]);

/* a stream is one of the logo's swirls: at its node it leaves along the node's own angle and, going
   inward, turns the way the logo's do (s = 1 - r / node radius, turn = 140s - 50s^2 degrees) */
export function streamPoint(g: Geo, node: Point, u: number): Point {
  const rn = Math.hypot(node[0], node[1]) || 1;
  const a = Math.atan2(node[1], node[0]);
  const turn = (th: number) => {
    const s = 1 - th / rn;
    return a - (140 * s - 50 * s * s) * D;
  };
  const r = lerp(g.core * 0.9, rn, u);
  const th = turn(r);
  const lim = hexh(th) * g.R - g.R * 0.035 * (1 - u * u * u);
  const soft = g.R * 0.05 * (1 - u) + 0.01;
  const gap = (r - lim) / soft;
  const rr = gap > 30 ? lim : r - soft * Math.log1p(Math.exp(gap));
  return [Math.cos(th) * rr, Math.sin(th) * rr];
}
export const streamPts = (g: Geo, node: Point, to = 1): Point[] => Array.from({ length: 81 }, (_, i) => streamPoint(g, node, (to * i) / 80));

/* where the work sits, outside the hexagon: two columns on a rounded arc around it */
export const rowX = (g: Geo, y: number) =>
  Math.max((g.R * 1.03 + 100) * Math.sqrt(Math.max(0.1, 1 - Math.pow(y / (g.R * 1.7), 2))), g.R * (0.866 + LOGO.node) + 62);
export const trunkX = (g: Geo, y: number) => rowX(g, y) - 34;

/** Blocks of rows, each as near to `want` as the others and the screen allow. */
export function pack(blocks: { want: number; h: number; y0?: number }[], lo: number, hi: number, gap: number) {
  let end = lo - gap;
  for (const b of blocks) {
    b.y0 = Math.max(end + gap, b.want - b.h / 2);
    end = b.y0 + b.h;
  }
  let next = hi + gap;
  for (const b of [...blocks].reverse()) {
    b.y0 = Math.min(b.y0!, next - gap - b.h);
    next = b.y0;
  }
}
