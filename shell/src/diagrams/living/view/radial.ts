// The overview, painted, and the same picture as shapes a metro line can take over.
import { GREY, ORANGE, TEAL } from "./base";
import { streamPts, sx, sy, toScreen } from "./geometry";
import { paintLabel } from "./labels";
import { alphaOf, linkOf, radius, RGB, screen, world } from "./motion";
import { drawCore, drawOutline } from "./paintLogo";
import { drawLinks, drawMark, drawStreams } from "./paintMarks";
import { drawPulses } from "./pulses";
import type { Shapes } from "./shapes";
import type { Engine } from "./state";
import { font } from "./text";

const ORDER = { idle: 0, branch: 1, tree: 2, leaf: 3, sub: 3, top: 4, project: 5, daemon: 0 };

function drawLabels(e: Engine, A: number) {
  e.ctx.textBaseline = "top";
  for (const l of e.labels) {
    const m = e.L!.by.get(l.id);
    if (!m) continue;
    const al = alphaOf(e, m) * A;
    if (al < 0.03) continue;
    const [x, y] = screen(e, m);
    paintLabel(e.ctx, l, x, y, al, e.measure);
  }
}

export function drawRadial(e: Engine, now: number, A: number, skip?: { has(id: string): boolean }) {
  const t = now / 1000;
  const L = e.L!;
  drawStreams(e, t, A, skip);
  drawOutline(e, A);
  drawLinks(e, A, skip);
  drawCore(e, t, A);
  [...L.marks]
    .sort((a, b) => ORDER[a.level] - ORDER[b.level])
    .forEach((m) => {
      if (m.level !== "daemon" && !skip?.has(m.id)) drawMark(e, m, t, e.seed(m.id), A);
    });
  drawPulses(e, A);
  drawLabels(e, A);
  if (!L.sectors.length && !e.partial) {
    const { ctx, g } = e;
    ctx.globalAlpha = A;
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    ctx.font = font(14);
    ctx.fillStyle = "#9aa4af";
    ctx.fillText("Nothing running", sx(g, 0), sy(g, 0) + g.core + 34);
    ctx.globalAlpha = 1;
  }
}

export function radialShapes(e: Engine): Shapes {
  const nodes: Shapes["nodes"] = new Map();
  const lines: Shapes["lines"] = new Map();
  for (const m of e.L!.marks) {
    if (!["project", "tree", "branch", "top"].includes(m.level)) continue;
    const [x, y] = screen(e, m);
    const rgb = m.stuck ? ORANGE : RGB(m.state);
    nodes.set(m.id, { x, y, r: radius(e, m), rgb });
    const l = m.level === "top" && m.pk ? streamPts(e.g, world(e, e.L!.by.get("p:" + m.pk)!), m.u) : linkOf(e, m, true);
    if (l) lines.set(m.id, { pts: toScreen(e.g, l), rgb: m.level === "project" ? (m.run ? TEAL : GREY) : rgb, a: 0.6, w: m.level === "project" ? 2.4 : 1.5 });
  }
  return { nodes, lines };
}
