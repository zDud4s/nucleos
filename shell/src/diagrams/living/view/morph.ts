// Every line keeps being itself: it bends from where it was to where it goes.
import { clamp, ease, lerp, type Point } from "./base";
import { path, resample } from "./draw";
import { drawMetro } from "./paintMetro";
import { drawRadial } from "./radial";
import type { Engine } from "./state";

export function drawMorph(e: Engine, now: number) {
  const trans = e.trans!;
  const { ctx } = e;
  const u = clamp((now - trans.t0) / trans.ms, 0, 1);
  const k = ease(u);
  const { from, to } = trans;
  if (!trans.fromMetro) drawRadial(e, now, Math.max(0, 1 - u * 2.2), from.lines);
  else if (!trans.toMetro) drawRadial(e, now, clamp(u * 2 - 1, 0, 1), to.lines);
  if (trans.toMetro) drawMetro(e, now, clamp(u * 2.4 - 1.4, 0, 1), false);
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  for (const key of new Set([...from.lines.keys(), ...to.lines.keys()])) {
    const a = from.lines.get(key);
    const b = to.lines.get(key);
    let pts: Point[], rgb: string, al: number, w: number;
    if (a && b) {
      const p = resample(a.pts, 90);
      const q = resample(b.pts, 90);
      pts = p.map((v, i) => [lerp(v[0], q[i][0], k), lerp(v[1], q[i][1], k)]);
      for (let i = 0, n = Math.round(30 * Math.sin(Math.PI * u)); i < n; i++)
        pts = pts.map((v, j) => (j && j < 89 ? [(pts[j - 1][0] + 2 * v[0] + pts[j + 1][0]) / 4, (pts[j - 1][1] + 2 * v[1] + pts[j + 1][1]) / 4] : v));
      rgb = u < 0.5 ? a.rgb : b.rgb;
      al = lerp(a.a, b.a, k);
      w = lerp(a.w, b.w, k);
    } else {
      const l = (a || b)!;
      pts = l.pts;
      rgb = l.rgb;
      w = l.w;
      al = l.a * (a ? Math.max(0, 1 - u * 2.2) : clamp(u * 2 - 1, 0, 1));
    }
    if (al < 0.02) continue;
    ctx.strokeStyle = `rgba(${rgb},${al})`;
    ctx.lineWidth = w;
    path(ctx, pts);
    ctx.stroke();
  }
  for (const key of new Set([...from.nodes.keys(), ...to.nodes.keys()])) {
    const a = from.nodes.get(key);
    const b = to.nodes.get(key);
    if (a && b) e.sprites.orb(ctx, u < 0.5 ? a.rgb : b.rgb, lerp(a.x, b.x, k), lerp(a.y, b.y, k), lerp(a.r, b.r, k), 1);
  }
  if (u >= 1) e.trans = null;
}
