// Canvas primitives of the drawing: polylines, travelling light, orbs and halos.
import { ORANGE, TEAL, clamp, lerp, type Point } from "./base";

export type Ctx = CanvasRenderingContext2D;

export function path(ctx: Ctx, points: readonly Point[]) {
  ctx.beginPath();
  points.forEach((p, i) => (i ? ctx.lineTo(p[0], p[1]) : ctx.moveTo(p[0], p[1])));
}

/** `n` points evenly spaced along a polyline. */
export function resample(pts: readonly Point[], n = 40): Point[] {
  const len = [0];
  for (let i = 1; i < pts.length; i++) len.push(len[i - 1] + Math.hypot(pts[i][0] - pts[i - 1][0], pts[i][1] - pts[i - 1][1]));
  const total = len[len.length - 1];
  const out: Point[] = [];
  let j = 1;
  for (let i = 0; i < n; i++) {
    const d = (total * i) / (n - 1);
    while (j < pts.length - 1 && len[j] < d) j++;
    const u = clamp((d - len[j - 1]) / (len[j] - len[j - 1] || 1), 0, 1);
    const a = pts[j - 1];
    const b = pts[j] || a;
    out.push([lerp(a[0], b[0], u), lerp(a[1], b[1], u)]);
  }
  return out;
}

export function bez(a: Point, b: Point, c: Point, d: Point, n = 16): Point[] {
  return Array.from({ length: n + 1 }, (_, i) => {
    const t = i / n;
    const v = 1 - t;
    return [0, 1].map((k) => v * v * v * a[k] + 3 * v * v * t * b[k] + 3 * v * t * t * c[k] + t * t * t * d[k]) as Point;
  });
}

/** Light travelling along a polyline: head at `u` (0..1), a short tail behind it. */
export function comet(ctx: Ctx, pts: readonly Point[], u: number, rgb: string, al: number, size: number) {
  const r = resample(pts, 80);
  const head = u * 79;
  for (let k = 14; k >= 0; k--) {
    const i = Math.round(head - k);
    if (i < 0 || i > 79) continue;
    ctx.fillStyle = `rgba(${k < 2 ? "235,255,255" : rgb},${al * Math.pow(1 - k / 15, 1.6)})`;
    ctx.beginPath();
    ctx.arc(r[i][0], r[i][1], size * (1 - k / 22), 0, 7);
    ctx.fill();
  }
}

export function drawRunArc(ctx: Ctx, x: number, y: number, r: number, a: number, al: number, thin?: number) {
  const len = 2.3;
  const n = 12;
  for (let i = 0; i < n; i++) {
    const f = (i + 1) / n;
    ctx.strokeStyle = `rgba(172,246,253,${al * f * f})`;
    ctx.lineWidth = (1 + 1.2 * f) * (thin || 1);
    ctx.beginPath();
    ctx.arc(x, y, r, a - len + (len * i) / n, a - len + (len * (i + 1)) / n + 0.02);
    ctx.stroke();
  }
  ctx.fillStyle = `rgba(214,253,255,${al})`;
  ctx.beginPath();
  ctx.arc(x + Math.cos(a) * r, y + Math.sin(a) * r, 1.4 * (thin || 1), 0, 7);
  ctx.fill();
}

const HALO = 2.3;
/* g-node-1 of logo.svg: solid to .72 of the disc, then a soft rim */
const STOPS: [number, number][] = [[0, 1], [0.2, 0.99], [0.4, 0.99], [0.58, 0.98], [0.72, 0.95], [0.82, 0.41], [0.9, 0.28], [1, 0]];

export type NodeKind = "on" | "stuck" | "quiet" | "idle" | "empty";

const NODE: Record<NodeKind, string[]> = {
  on: ["236,250,250", "209,251,251", "175,251,251", "152,251,251", "128,250,250", "0,178,211", "22,169,199", "22,169,199", TEAL],
  stuck: ["255,240,224", "255,221,188", "255,196,138", "255,176,98", "246,152,64", "220,120,40", "220,120,40", "220,120,40", ORANGE],
  quiet: ["206,214,221", "184,194,203", "162,173,184", "141,153,164", "122,134,146", "96,108,120", "96,108,120", "96,108,120", "154,164,175"],
  idle: ["78,116,122", "68,104,110", "55,88,95", "45,76,83", "38,66,73", "30,60,68", "30,60,68", "30,60,68", "62,150,165"],
  empty: ["104,152,158", "90,138,144", "75,122,130", "62,108,117", "52,94,103", "36,82,92", "36,82,92", "36,82,92", "62,170,185"],
};

/** The pre-painted discs of one drawing. */
export class Sprites {
  private cache = new Map<string, HTMLCanvasElement>();

  private sprite(key: string, size: number, paint: (g: Ctx) => void) {
    let c = this.cache.get(key);
    if (!c) {
      c = document.createElement("canvas");
      c.width = c.height = size;
      paint(c.getContext("2d")!);
      this.cache.set(key, c);
    }
    return c;
  }

  orb(ctx: Ctx, rgb: string, x: number, y: number, r: number, al: number) {
    const c = this.sprite("orb " + rgb, 128, (g) => {
      const f = g.createRadialGradient(64, 58, 0, 64, 64, 63);
      const stops =
        rgb === ORANGE ? ["#ffc68c", "#ffb062", "#f7993f"] : rgb === TEAL ? ["#cdfcff", "#a0f5fb", "#74e8f2"] : ["#8b95a1", "#6f7884", "#59616c"];
      stops.forEach((s, i) => f.addColorStop([0, 0.55, 1][i], s));
      g.fillStyle = f;
      g.beginPath();
      g.arc(64, 64, 63, 0, 7);
      g.fill();
    });
    ctx.globalAlpha = al;
    ctx.drawImage(c, x - r, y - r, r * 2, r * 2);
    ctx.globalAlpha = 1;
  }

  halo(ctx: Ctx, rgb: string, x: number, y: number, r: number, al: number) {
    const c = this.sprite("halo " + rgb, 128, (g) => {
      const f = g.createRadialGradient(64, 64, (64 / HALO) * 0.9, 64, 64, 64);
      f.addColorStop(0, `rgba(${rgb},.42)`);
      f.addColorStop(0.3, `rgba(${rgb},.13)`);
      f.addColorStop(1, `rgba(${rgb},0)`);
      g.fillStyle = f;
      g.beginPath();
      g.arc(64, 64, 64, 0, 7);
      g.fill();
    });
    ctx.globalAlpha = al;
    ctx.drawImage(c, x - r * HALO, y - r * HALO, r * HALO * 2, r * HALO * 2);
    ctx.globalAlpha = 1;
  }

  /** A corner node in the logo's own look; its colour is the state. */
  logoNode(ctx: Ctx, kind: NodeKind, x: number, y: number, r: number, al: number) {
    const c = this.sprite("node " + kind, 256, (g) => {
      const f = g.createRadialGradient(128, 128, 0, 128, 128, 128);
      STOPS.forEach(([at, a], i) => f.addColorStop(at, `rgba(${NODE[kind][i]},${a})`));
      g.fillStyle = f;
      g.fillRect(0, 0, 256, 256);
    });
    this.halo(ctx, NODE[kind][8], x, y, r * 0.8, al * (kind === "on" || kind === "stuck" ? 0.9 : 0.35));
    ctx.globalAlpha = al;
    ctx.drawImage(c, x - r, y - r, r * 2, r * 2);
    ctx.globalAlpha = 1;
  }

  dispose() {
    for (const c of this.cache.values()) c.width = c.height = 0;
    this.cache.clear();
  }
}
