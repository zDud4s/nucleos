// The metro, painted: axis, lines, stations, names, and the closer look at one branch.
import { GREY, ORANGE, TEAL, clamp, lerp, type Point } from "./base";
import { path, type Ctx } from "./draw";
import type { DrawnLane, Metro, Station } from "./metro";
import { clockOf, dur, WORK } from "./metroModel";
import type { Engine } from "./state";
import { fitParts, font, overlaps, type Box } from "./text";

function glyph(ctx: Ctx, kind: string, x: number, y: number, rgb: string, al: number, r: number) {
  ctx.fillStyle = `rgba(${rgb},${al})`;
  ctx.strokeStyle = `rgba(${rgb},${al})`;
  ctx.lineWidth = 2;
  ctx.beginPath();
  if (kind === "Agent run") {
    ctx.arc(x, y, r, 0, 7);
    ctx.fill();
  } else if (kind === "Test") {
    ctx.rect(x - r * 0.85, y - r * 0.85, r * 1.7, r * 1.7);
    ctx.fill();
  } else if (kind === "Fix") {
    ctx.moveTo(x, y - r * 1.2);
    ctx.lineTo(x + r * 1.2, y);
    ctx.lineTo(x, y + r * 1.2);
    ctx.lineTo(x - r * 1.2, y);
    ctx.fill();
  } else if (kind === "Failed") {
    ctx.moveTo(x - r * 0.8, y - r * 0.8);
    ctx.lineTo(x + r * 0.8, y + r * 0.8);
    ctx.moveTo(x + r * 0.8, y - r * 0.8);
    ctx.lineTo(x - r * 0.8, y + r * 0.8);
    ctx.stroke();
  } else if (kind === "Passed" || kind === "Finished") {
    ctx.moveTo(x - r, y);
    ctx.lineTo(x - r * 0.25, y + r * 0.75);
    ctx.lineTo(x + r, y - r * 0.8);
    ctx.stroke();
  } else if (kind === "Dropped" || kind === "Ended") {
    ctx.moveTo(x, y - r * 1.3);
    ctx.lineTo(x, y + r * 1.3);
    ctx.stroke();
  } else {
    ctx.arc(x, y, r * (kind === "Merged" ? 1 : 0.8), 0, 7);
    ctx.fillStyle = `rgba(11,13,16,${al})`;
    ctx.fill();
    ctx.stroke();
  }
}

const stationRgb = (s: Station) =>
  s.orange ? ORANGE : s.running ? TEAL : s.kind === "Passed" || s.result === "Passed" || s.kind === "Merged" ? "170,224,230" : "200,208,216";

function drawAxis(e: Engine, m: Metro, A: number) {
  const { ctx } = e;
  ctx.font = font(12);
  ctx.textBaseline = "top";
  ctx.textAlign = "center";
  ctx.strokeStyle = `rgba(120,134,148,${0.3 * A})`;
  ctx.lineWidth = 1;
  for (const p of m.parts) {
    path(ctx, [[p.xa, m.axisY], [p.xb, m.axisY]]);
    ctx.stroke();
  }
  for (const t of m.ticks) {
    ctx.strokeStyle = `rgba(120,134,148,${0.09 * A})`;
    path(ctx, [[t.x, m.top], [t.x, m.axisY]]);
    ctx.stroke();
    ctx.fillStyle = `rgba(123,133,145,${A})`;
    ctx.fillText(t.text, t.x, m.axisY + 7);
  }
  let labelled = -1e9;
  for (let i = 1; i < m.parts.length; i++) {
    const a = m.parts[i - 1].xb;
    const b = m.parts[i].xa;
    const c = (a + b) / 2;
    ctx.strokeStyle = `rgba(160,172,184,${0.8 * A})`;
    ctx.lineWidth = 1.2;
    path(ctx, [[a, m.axisY], [c - 5, m.axisY - 6], [c + 5, m.axisY + 6], [b, m.axisY]]);
    ctx.stroke();
    const said = dur(m.parts[i].gap!);
    const half = e.measure.width(said, 12, 400) / 2;
    if (c - half > labelled + 8) {
      ctx.textBaseline = "bottom";
      ctx.fillStyle = `rgba(123,133,145,${A})`;
      ctx.fillText(said, c, m.top - 2);
      ctx.textBaseline = "top";
      labelled = c + half;
    }
    ctx.strokeStyle = `rgba(120,134,148,${0.16 * A})`;
    ctx.setLineDash([2, 6]);
    path(ctx, [[c, m.top], [c, m.axisY - 9]]);
    ctx.stroke();
    ctx.setLineDash([]);
  }
  ctx.strokeStyle = `rgba(${TEAL},${0.4 * A})`;
  ctx.lineWidth = 1;
  path(ctx, [[m.x1, m.top - 6], [m.x1, m.axisY]]);
  ctx.stroke();
  ctx.fillStyle = `rgba(${TEAL},${A})`;
  ctx.fillText("Now", m.x1, m.axisY + 7);
}

function drawLine(e: Engine, m: Metro, l: DrawnLane, al: number, now: number, one: boolean) {
  const { ctx } = e;
  const big = one && !l.trunk;
  const base = l.trunk ? 3 : big ? 4 : 2.2;
  const past = l.rgb === GREY ? "126,146,160" : l.rgb;
  const stroke = (pts: Point[]) => {
    path(ctx, pts);
    ctx.stroke();
  };
  ctx.strokeStyle = `rgba(${past},${(l.stuck || l.running ? 0.6 : 0.45) * al})`;
  ctx.lineWidth = base;
  stroke([...l.rise, [l.solidTo, l.y]]);
  if (l.stem) {
    ctx.setLineDash([1, 4]);
    ctx.strokeStyle = `rgba(${past},${0.28 * al})`;
    ctx.lineWidth = 1;
    stroke(l.stem);
    ctx.setLineDash([]);
  }
  if (l.pre) {
    ctx.strokeStyle = `rgba(${past},${0.9 * al})`;
    ctx.lineWidth = 1.6;
    for (const d of [8, 15]) stroke([[l.xa - d + 4, l.y - 5], [l.xa - d, l.y], [l.xa - d + 4, l.y + 5]]);
  }
  if (l.fall.length) stroke([[l.solidTo, l.y], [l.end, l.y], ...l.fall]);
  if (l.solidTo < l.end - 2) {
    ctx.setLineDash([1, 7]);
    ctx.lineWidth = 1.6;
    stroke([[l.solidTo, l.y], [l.end, l.y]]);
    ctx.setLineDash([]);
  }
  /* what was being done, as thickness on the line; waiting is dashed */
  for (const [a, b, type] of [...l.periods].sort((p, q) => "WBFT".indexOf(p[2]) - "WBFT".indexOf(q[2]))) {
    const xa = clamp(m.axis!.X(a), l.start, l.end);
    const xb = clamp(m.axis!.X(b), l.start, l.end);
    if (xb - xa < 1) continue;
    const pts: Point[] = Array.from({ length: 13 }, (_, i) => {
      const x = lerp(xa, xb, i / 12);
      return [x, l.yAt(x)];
    });
    const live = l.running && b >= m.model.now - 150;
    const red = l.bad && b >= l.bad[0] && a <= l.bad[1] + 300;
    const rgb = live ? TEAL : red || l.stuck ? ORANGE : "150,178,192";
    if (type === "W") {
      ctx.strokeStyle = `rgba(11,13,16,${al})`;
      ctx.lineWidth = base + 1.5;
      stroke(pts);
      ctx.setLineDash([5, 5]);
      ctx.strokeStyle = `rgba(${l.stuck ? ORANGE : GREY},${0.55 * al})`;
      ctx.lineWidth = 1.4;
      stroke(pts);
      ctx.setLineDash([]);
      continue;
    }
    ctx.lineCap = "butt";
    ctx.strokeStyle = `rgba(${rgb},${(live ? 0.95 : 0.72) * al})`;
    ctx.lineWidth = base * 2.1 * (big ? 1.2 : 1);
    stroke(pts);
    ctx.lineCap = "round";
    if (live && e.animated) {
      ctx.setLineDash([3, 14]);
      ctx.lineDashOffset = -now / 40;
      ctx.strokeStyle = `rgba(230,255,255,${0.8 * al})`;
      ctx.lineWidth = 2;
      stroke(pts);
      ctx.setLineDash([]);
    }
  }
}

function disc(ctx: Ctx, x: number, y: number, r: number, style: string) {
  ctx.fillStyle = style;
  ctx.beginPath();
  ctx.arc(x, y, r, 0, 7);
  ctx.fill();
}

function drawStations(e: Engine, l: DrawnLane, al: number, pulse: number, one: boolean) {
  const { ctx } = e;
  const r = one && !l.trunk ? 6.5 : 4.6;
  if (l.running) {
    e.sprites.halo(ctx, TEAL, l.end, l.y, 7 + 2 * pulse, al);
    disc(ctx, l.end, l.y, 4.5 + pulse, `rgba(214,253,255,${al})`);
  } else if (!l.fall.length && !(l.merged && l.marks.length && Math.abs(l.marks[l.marks.length - 1].x - l.end) < 12)) {
    disc(ctx, l.end, l.y, 3.4, `rgba(${l.rgb},${al})`);
  }
  for (const s of l.marks) {
    const rgb = s.orange ? ORANGE : stationRgb(s.shown[s.shown.length - 1]);
    disc(ctx, s.x, s.y, r + 2.4, `rgba(11,13,16,${al})`);
    if (s.shown.length > 1) {
      disc(ctx, s.x, s.y, 8.5, `rgba(27,31,38,${al})`);
      ctx.strokeStyle = `rgba(${rgb},${0.9 * al})`;
      ctx.lineWidth = 1.4;
      ctx.stroke();
      ctx.font = font(12, 650);
      ctx.textAlign = "center";
      ctx.textBaseline = "middle";
      ctx.fillStyle = `rgba(${rgb},${al})`;
      ctx.fillText(String(Math.min(99, s.shown.length)), s.x, s.y + 0.5);
      /* a failure inside a group stays in sight */
      if (s.red) glyph(ctx, "Failed", s.x, s.y - 15, s.orange ? ORANGE : "232,236,240", al, 4);
    } else glyph(ctx, s.shown[0].kind, s.x, s.y, rgb, al, r);
    if (e.mhover && e.mhover.mark === s) {
      ctx.strokeStyle = "rgba(230,250,255,.9)";
      ctx.lineWidth = 1.2;
      ctx.beginPath();
      ctx.arc(s.x, s.y, 11, 0, 7);
      ctx.stroke();
    }
  }
}

/* names, in a column of their own past "now": no line runs under them */
function drawNames(e: Engine, m: Metro, A: number, dimmed: (key: string) => number) {
  const { ctx } = e;
  const names: Metro["names"] = [];
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  for (const l of [...m.lanes, ...(m.fold ? [m.fold] : [])]) {
    const fold = l.key === "fold";
    const lane = fold ? null : (l as DrawnLane);
    const two = m.gap >= 36 || !!lane?.trunk;
    const x = m.x1 + 16;
    const y = l.y;
    ctx.globalAlpha = A * dimmed(l.key);
    const name = e.measure.cut(l.name, m.labelW, 13, 600);
    ctx.font = font(13, 600);
    ctx.fillStyle = "#e6e9ee";
    ctx.fillText(name, x, two && l.state ? y - 8 : y);
    let lw = 0;
    if (two && l.state) {
      /* the folded row's counts stay in the column: whole ones are left out, the tooltip has them all */
      const said = fold
        ? fitParts(l.state.split(" · "), (kept) => e.measure.width(kept.join(" · "), 12, 400) <= m.labelW).join(" · ")
        : e.measure.cut(l.state, m.labelW, 12, 400);
      lw = e.measure.width(said, 12, 400);
      ctx.font = font(12);
      ctx.fillStyle = lane?.stuck ? "#f0903c" : lane?.running ? "#3edaec" : "#9aa4af";
      ctx.fillText(said, x, y + 8);
    }
    ctx.globalAlpha = 1;
    names.push({ lane: l.key, x, y: y - (two && l.state ? 16 : 8), w: Math.max(e.measure.width(name, 13, 600), lw), h: two && l.state ? 32 : 16 });
  }
  m.names = names;
}

/* the closer look: every station says what and when, periods say what they are, and a total */
function drawClose(e: Engine, m: Metro, A: number) {
  const { ctx } = e;
  const l = m.lanes[m.lanes.length - 1];
  const boxes: Box[] = [];
  const note = (text: string, x: number, y: number, color: string, size: number) => {
    const w = e.measure.width(text, size, 400);
    const box = { x: clamp(x - w / 2, 6, m.x1 - w - 4), y: y - size / 2 - 2, w, h: size + 4 };
    if (boxes.some((b) => overlaps({ x: box.x - 6, y: box.y, w: box.w + 12, h: box.h }, b))) return false;
    boxes.push(box);
    ctx.globalAlpha = A;
    ctx.font = font(size);
    ctx.textAlign = "left";
    ctx.textBaseline = "middle";
    ctx.fillStyle = color;
    ctx.fillText(text, box.x, y);
    ctx.globalAlpha = 1;
    m.notes.push({ ...box, text });
    return true;
  };
  for (const s of l.marks) {
    const last = s.shown[s.shown.length - 1];
    const text =
      s.shown.length > 1
        ? s.shown.length + " steps · " + clockOf(s.shown[0].t)
        : (last.result && last.kind === "Test" ? last.kind + " " + last.result.toLowerCase() : last.kind) + " · " + clockOf(last.t);
    for (const dy of s.red && s.shown.length > 1 ? [-32, -48, -64] : [-22, -40, -58])
      if (note(text, s.x, l.y + dy, s.orange ? "#f0903c" : "#c9d1d9", 12.5)) {
        ctx.strokeStyle = `rgba(150,162,176,${0.3 * A})`;
        ctx.lineWidth = 1;
        path(ctx, [[s.x, l.y - 11], [s.x, l.y + dy + 9]]);
        ctx.stroke();
        break;
      }
  }
  const sum: Record<string, number> = {};
  for (const [a, b, type] of l.periods) {
    const xa = m.axis!.X(a);
    const xb = m.axis!.X(b);
    const text = WORK[type] + " " + dur(b - a);
    if (xb - xa > e.measure.width(text, 12, 400) + 8) note(text, (xa + xb) / 2, l.y + 24, "#9aa4af", 12);
    sum[type] = (sum[type] || 0) + b - a;
  }
  const words = [["B", "agent"], ["T", "tests"], ["F", "fixing"], ["W", "waiting"]].filter((k) => sum[k[0]]).map((k) => dur(sum[k[0]]) + " " + k[1]);
  if (words.length) note("In total: " + words.join(" · "), (m.x0 + m.x1) / 2, m.trunkY + 24, "#c9d1d9", 13);
}

export function drawMetro(e: Engine, now: number, A: number, lines: boolean) {
  const m = e.M;
  if (!m) return;
  const { ctx } = e;
  if (m.model.level === "none") {
    ctx.globalAlpha = A;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.font = font(14);
    ctx.fillStyle = "#9aa4af";
    ctx.fillText("No history", e.W / 2, e.H / 2);
    ctx.globalAlpha = 1;
    return;
  }
  const one = m.model.level === "branch";
  const pulse = e.animated ? (Math.sin(now / 420) + 1) / 2 : 0.5;
  const dimmed = (key: string) => (!e.mhover || e.mhover.lane === key ? 1 : 0.35);
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  drawAxis(e, m, A);
  if (lines) for (const l of m.lanes) drawLine(e, m, l, A * dimmed(l.key), now, one);
  for (const l of m.lanes) drawStations(e, l, A * dimmed(l.key), pulse, one);
  drawNames(e, m, A, dimmed);
  if (m.fold) {
    ctx.setLineDash([2, 5]);
    ctx.strokeStyle = `rgba(${GREY},${0.6 * A})`;
    ctx.lineWidth = 1.6;
    path(ctx, [[m.fold.xa, m.fold.y], [m.x1, m.fold.y]]);
    ctx.stroke();
    ctx.setLineDash([]);
  }
  m.notes = [];
  if (one) drawClose(e, m, A);
}
