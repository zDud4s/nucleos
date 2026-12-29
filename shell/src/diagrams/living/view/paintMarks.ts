// The streams, the lines of work and the marks of the overview.
import { GREY, ORANGE, TEAL, lerp, type Point } from "./base";
import { drawRunArc, path } from "./draw";
import { cornerPt, hexVerts, streamPts, toScreen } from "./geometry";
import type { Mark } from "./marks";
import { alphaOf, linkOf, radius, RGB, screen, world } from "./motion";
import type { Engine } from "./state";
import { font } from "./text";

type Skip = { has(id: string): boolean } | undefined;

/* a swirl: thin at the daemon, wide at its node, like the logo's */
function ribbon(e: Engine, pts: Point[], w0: number, w1: number, rgb: string, al: number) {
  const n = pts.length - 1;
  const a: Point[] = [];
  const b: Point[] = [];
  for (let i = 0; i <= n; i++) {
    const p = pts[Math.max(0, i - 1)];
    const q = pts[Math.min(n, i + 1)];
    const len = Math.hypot(q[0] - p[0], q[1] - p[1]) || 1;
    const w = lerp(w0, w1, Math.pow(i / n, 1.4)) / 2;
    const nx = (-(q[1] - p[1]) / len) * w;
    const ny = ((q[0] - p[0]) / len) * w;
    a.push([pts[i][0] + nx, pts[i][1] + ny]);
    b.push([pts[i][0] - nx, pts[i][1] - ny]);
  }
  path(e.ctx, a.concat(b.reverse()));
  e.ctx.closePath();
  e.ctx.fillStyle = `rgba(${rgb},${al})`;
  e.ctx.fill();
}

/** One stream to each place on the hexagon, as thick and bright as what runs there. */
export function drawStreams(e: Engine, t: number, A: number, skip: Skip) {
  const { ctx, g } = e;
  const L = e.L!;
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  const items = L.marks
    .filter((m) => m.level === "project" || m.level === "idle" || (m.level === "top" && !m.pk))
    .map((m) => ({ m: m as Mark | null, node: world(e, m), al: A * alphaOf(e, m), run: m.level === "top" ? 1 : m.run || 0 }))
    .concat(L.free.map((k) => ({ m: null, node: cornerPt(g, k), al: A * (e.chain ? 0.3 : 1), run: 0 })));
  for (const { m, node, al, run } of items) {
    if (m && skip?.has(m.id)) continue;
    const corner = !m || (m.corner !== null && m.corner !== undefined);
    const pts = toScreen(g, streamPts(g, node));
    const rgb = m && m.stuck ? ORANGE : run ? "52,216,231" : "38,160,180";
    const w = g.R * (corner ? 0.075 : 0.03) * (run ? 1 + Math.min(0.5, run * 0.08) : 0.8);
    const a = run ? 0.5 + Math.min(0.3, run * 0.06) : corner ? 0.2 : 0.1;
    ctx.save();
    path(ctx, hexVerts(g, g.R));
    ctx.closePath();
    ctx.clip();
    ribbon(e, pts, 1, w * 2.1, rgb, a * 0.16 * al);
    ribbon(e, pts, 0.8, w, rgb, a * 0.55 * al);
    ctx.restore();
    if (corner) {
      path(ctx, pts);
      ctx.strokeStyle = `rgba(${rgb},${a * 0.5 * al})`;
      ctx.lineWidth = 1.2;
      ctx.stroke();
    }
    if (run && e.animated) {
      ctx.setLineDash([3, 22]);
      ctx.lineDashOffset = -t * (20 + Math.min(30, run * 5));
      path(ctx, pts);
      ctx.strokeStyle = `rgba(220,254,255,${0.75 * al})`;
      ctx.lineWidth = Math.min(2.6, 1.2 + run * 0.4);
      ctx.stroke();
      ctx.setLineDash([]);
    }
  }
}

export function drawLinks(e: Engine, A: number, skip: Skip) {
  const { ctx, g } = e;
  const L = e.L!;
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  /* one trunk per project, drawn once, however many lines branch off it */
  for (const tk of L.trunks) {
    const m = L.by.get("p:" + tk.pk);
    if (!m || skip?.has(m.id)) continue;
    path(ctx, toScreen(g, tk.pts));
    ctx.strokeStyle = `rgba(${tk.busy ? TEAL : GREY},${(tk.busy ? 0.46 : 0.3) * A * alphaOf(e, m)})`;
    ctx.lineWidth = L.full ? 2.2 : 1.4;
    ctx.stroke();
  }
  for (const m of L.marks) {
    if (!["tree", "branch", "leaf", "sub"].includes(m.level) || skip?.has(m.id)) continue;
    const p = L.by.get(m.parent!)!;
    let pts = linkOf(e, m, true);
    if (!pts) continue;
    const on = !!e.chain && e.chain.has(m.id) && e.chain.has(p.id);
    const al = A * Math.min(alphaOf(e, m), alphaOf(e, p));
    const small = m.level === "leaf" || m.level === "sub";
    if (m.own && !on) pts = pts.slice(m.own);
    ctx.strokeStyle = `rgba(${on ? "214,253,255" : RGB(m.state)},${(on ? 0.95 : small ? 0.45 : m.state === "quiet" ? 0.34 : 0.6) * al})`;
    ctx.lineWidth = (small ? 1 : m.level === "tree" ? (L.full ? 1.8 : 1.2) : 1.6) + (on ? 0.6 : 0);
    path(ctx, toScreen(g, pts));
    ctx.stroke();
  }
}

function circle(e: Engine, x: number, y: number, r: number, style: string, width: number) {
  e.ctx.strokeStyle = style;
  e.ctx.lineWidth = width;
  e.ctx.beginPath();
  e.ctx.arc(x, y, r, 0, 7);
  e.ctx.stroke();
}

export function drawMark(e: Engine, m: Mark, t: number, seed: number, A: number) {
  const al = A * alphaOf(e, m);
  if (al < 0.02) return;
  const { ctx, sprites } = e;
  const [x, y] = screen(e, m);
  const r = radius(e, m);
  const rgb = RGB(m.state);
  const breathe = !e.animated ? 0 : Math.sin(t * 1.3 + seed) * 0.5 + 0.5;
  const spin = !e.animated ? seed : t * 1.9 + seed;
  if (m.level === "project") {
    sprites.logoNode(ctx, m.stuck ? "stuck" : m.state === "quiet" ? "quiet" : "on", x, y, r, al);
    if (m.run) circle(e, x, y, r * (1.02 + 0.06 * breathe), `rgba(214,253,255,${al * (0.25 + 0.35 * breathe)})`, 1.4);
  } else if (m.level === "idle") {
    sprites.logoNode(ctx, "idle", x, y, r, al);
  } else if (m.kind === "fold") {
    ctx.fillStyle = `rgba(18,22,28,${al})`;
    ctx.beginPath();
    ctx.arc(x, y, r, 0, 7);
    ctx.fill();
    ctx.strokeStyle = `rgba(${rgb},${al * 0.9})`;
    ctx.lineWidth = 1.5;
    ctx.setLineDash([3, 3]);
    ctx.stroke();
    ctx.setLineDash([]);
  } else if (m.level === "tree") {
    if (m.state !== "quiet") sprites.halo(ctx, rgb, x, y, r, al * (0.6 + 0.3 * breathe));
    sprites.orb(ctx, m.state === "testing" ? TEAL : rgb, x, y, m.state === "testing" ? r * 0.82 : r, al);
    if (m.tests) drawRunArc(ctx, x, y, r * 1.42, spin, al);
    if (m.state === "stuck") circle(e, x, y, r * (1.35 + 0.25 * breathe), `rgba(${ORANGE},${al * (0.75 - 0.35 * breathe)})`, 1.4);
  } else if (m.level === "branch") {
    if (m.state !== "quiet") sprites.halo(ctx, rgb, x, y, r, al * 0.5);
    sprites.orb(ctx, rgb, x, y, r, al);
  } else if (m.level === "top") {
    sprites.halo(ctx, TEAL, x, y, r, al * (0.6 + 0.4 * breathe));
    if (m.kind === "test") {
      sprites.orb(ctx, TEAL, x, y, r * 0.5, al);
      drawRunArc(ctx, x, y, r, spin, al);
    }
    if (m.count! > 1) {
      ctx.font = font(12);
      ctx.textAlign = "center";
      ctx.textBaseline = "top";
      ctx.fillStyle = `rgba(154,164,175,${al})`;
      ctx.fillText(m.name, x, y + r + 6);
    }
    if (m.kind !== "test") sprites.orb(ctx, TEAL, x, y, m.kind === "session" ? r * 0.72 : r, al);
    if (m.kind === "session") circle(e, x, y, r * 1.15, `rgba(${TEAL},${al * 0.9})`, 1.3);
  } else if (m.kind === "agent" || m.kind === "sub") {
    const bob = !e.animated ? 0 : Math.sin(t * 3 + seed);
    sprites.halo(ctx, TEAL, x, y, r * (1.25 + 0.35 * bob), al);
    sprites.orb(ctx, TEAL, x, y, r, al);
  } else {
    circle(e, x, y, r, `rgba(${TEAL},${al * 0.35})`, 1.2);
    drawRunArc(ctx, x, y, r, spin * 1.4, al);
  }
  if (e.hover === m.id) circle(e, x, y, r + 5, "rgba(230,250,255,.9)", 1.2);
}
