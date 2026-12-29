// The logo itself: the hexagon, its swirls, and the daemon in the middle.
import { GREY, TEAL } from "./base";
import { drawRunArc, path } from "./draw";
import { cornerPt, hexVerts, LOGO, sx, sy } from "./geometry";
import type { Engine } from "./state";
import { SWIRLS } from "./swirls";

let swirlPaths: Path2D[] | null = null;
function swirls() {
  if (typeof Path2D === "undefined") return [];
  return (swirlPaths ??= SWIRLS.map((d) => new Path2D(d)));
}

/** The logo's swirls themselves, under the one uniform scale: part of the mark, not data. */
function drawSwirls(e: Engine, A: number) {
  const { ctx, g } = e;
  const k = g.R / 310;
  ctx.save();
  ctx.translate(sx(g, 0), sy(g, 0));
  ctx.scale(k, k);
  ctx.translate(-511.625, -509.714);
  for (const p of swirls()) {
    ctx.strokeStyle = `rgba(34,161,181,${0.07 * A})`;
    ctx.lineWidth = 11;
    ctx.stroke(p);
    ctx.strokeStyle = `rgba(23,228,255,${0.1 * A})`;
    ctx.lineWidth = 4;
    ctx.stroke(p);
    ctx.fillStyle = `rgba(150,238,248,${0.42 * A})`;
    ctx.fill(p);
  }
  ctx.restore();
}

/** The hexagon of the logo: faint inner fill, the edge stroke and its hot line, at the logo's widths. */
export function drawOutline(e: Engine, A: number) {
  const { ctx, g } = e;
  const R = g.R;
  const vert = hexVerts(g, R);
  const dim = e.chain ? 0.5 : 1;
  ctx.lineJoin = "round";
  ctx.lineCap = "round";
  path(ctx, hexVerts(g, R * LOGO.fill));
  ctx.closePath();
  const fill = ctx.createRadialGradient(sx(g, 0), sy(g, 0), 0, sx(g, 0), sy(g, 0), R);
  fill.addColorStop(0, `rgba(26,176,192,${0.05 * A})`);
  fill.addColorStop(0.65, `rgba(26,176,192,${0.07 * A})`);
  fill.addColorStop(1, `rgba(26,176,192,${0.15 * A})`);
  ctx.fillStyle = fill;
  ctx.fill();
  drawSwirls(e, A * dim);
  const strokes: [number, number, string][] = [
    [R * LOGO.body * 3, 0.05, "34,161,181"],
    [R * LOGO.body * 1.8, 0.09, "34,161,181"],
    [R * LOGO.body, 0.26, "23,228,255"],
    [R * LOGO.hot, 0.5, "110,235,248"],
    [R * LOGO.hot * 0.34, 0.8, "244,255,255"],
  ];
  for (const [w, a, c] of strokes) {
    path(ctx, vert);
    ctx.closePath();
    ctx.strokeStyle = `rgba(${c},${a * A * dim})`;
    ctx.lineWidth = w;
    ctx.stroke();
  }
  for (const k of e.L!.free) {
    const [x, y] = cornerPt(g, k);
    e.sprites.logoNode(ctx, "empty", sx(g, x), sy(g, y), g.nr, A * dim);
  }
}

function hexAt(e: Engine, x: number, y: number, r: number) {
  path(e.ctx, Array.from({ length: 6 }, (_, i) => [x + Math.cos(-Math.PI / 2 + (i * Math.PI) / 3) * r, y + Math.sin(-Math.PI / 2 + (i * Math.PI) / 3) * r]));
  e.ctx.closePath();
}

/** The thick hexagon in the middle: the daemon. */
export function drawCore(e: Engine, t: number, A: number) {
  const { ctx, g } = e;
  const x = sx(g, 0);
  const y = sy(g, 0);
  const al = A * (e.chain && !e.chain.has("daemon") ? 0.45 : 1);
  const b = !e.animated ? 0 : Math.sin(t * 1.1);
  const R = g.core;
  const hole = (R * LOGO.hole) / LOGO.core;
  const grey = e.stale;
  e.sprites.halo(ctx, grey ? GREY : TEAL, x, y, R * (1.05 + 0.04 * b), al * (grey ? 0.15 : 0.75 + 0.25 * b));
  hexAt(e, x, y, R);
  ctx.fillStyle = grey ? `rgba(120,128,138,${al})` : `rgba(175,254,251,${al})`;
  ctx.fill();
  hexAt(e, x, y, hole);
  ctx.fillStyle = `rgba(11,24,30,${al})`;
  ctx.fill();
  const inner = ctx.createRadialGradient(x, y, 0, x, y, hole);
  inner.addColorStop(0, `rgba(5,182,209,${al * 0.25})`);
  inner.addColorStop(1, `rgba(5,182,209,${al * (grey ? 0.15 : 0.95)})`);
  hexAt(e, x, y, hole);
  ctx.fillStyle = inner;
  ctx.fill();
  if (e.L!.by.get("daemon")!.testing) {
    drawRunArc(ctx, x, y, R * 1.22, !e.animated ? -1 : t * 1.7, al, 2);
    ctx.strokeStyle = `rgba(${TEAL},${al * 0.2})`;
    ctx.lineWidth = 1.5;
    ctx.beginPath();
    ctx.arc(x, y, R * 1.22, 0, 7);
    ctx.stroke();
  }
  const k = (performance.now() - e.corePulse) / 900;
  if (k >= 0 && k < 1 && e.animated) {
    hexAt(e, x, y, R * (1 + k * 0.6));
    ctx.strokeStyle = `rgba(214,253,255,${al * (1 - k) * 0.9})`;
    ctx.lineWidth = 3 * (1 - k) + 1;
    ctx.stroke();
  }
  if (e.hover === "daemon") {
    hexAt(e, x, y, R + 6);
    ctx.strokeStyle = "rgba(230,250,255,.9)";
    ctx.lineWidth = 1.2;
    ctx.stroke();
  }
}
