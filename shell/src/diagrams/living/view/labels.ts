// Labels of the radial picture: each has its own place by construction.
import { clamp } from "./base";
import { countWords, type Counts, type Word } from "./counts";
import type { Ctx } from "./draw";
import { sx, sy, trunkX, type Geo } from "./geometry";
import type { Mark, Radial } from "./marks";
import { fitParts, font, type Box, type Measure } from "./text";

export interface LabelLine {
  text: string;
  size: number;
  weight: number;
  dim?: boolean;
  parts?: Word[];
}

export interface Label {
  id: string;
  /** From the mark to the box's corner: the label rides its mark. */
  dx: number;
  dy: number;
  box: Box;
  align: CanvasTextAlign;
  lines: LabelLine[];
}

const SEP = "  ·  ";

function countRows(c: Counts, per: number): LabelLine[] {
  const w = countWords(c);
  const rows: LabelLine[] = [];
  for (let i = 0; i < w.length; i += per) {
    const parts = w.slice(i, i + per);
    rows.push({ parts, size: 12, weight: 400, text: parts.map((p) => p[0]).join(SEP) });
  }
  return rows;
}

/* what is left out first when a count line is too long: stuck outlasts testing and sessions */
const keep = ([text, cls]: Word) => (cls === "q" ? 0 : text.endsWith("testing") ? 1 : cls === "s" ? 3 : 2);

function fitRow(c: Counts, fits: (text: string) => boolean): LabelLine[] {
  const words = countWords(c);
  const text = (kept: readonly Word[]) => kept.map((p) => p[0]).join(SEP);
  const parts = fitParts(words, (kept) => fits(text(kept)), [...words].sort((a, b) => keep(a) - keep(b)));
  return parts.length ? [{ parts, size: 12, weight: 400, text: text(parts) }] : [];
}

/** Where the first trunk right of `left` passes between `top` and `bottom`, on screen. */
export function trunkAfter(L: Radial, g: Geo, left: number, top: number, bottom: number) {
  let first = Infinity;
  for (const t of L.trunks)
    for (let i = 1; i < t.pts.length; i++) {
      const [a, b] = [t.pts[i - 1], t.pts[i]];
      const x = sx(g, Math.min(a[0], b[0]));
      if (x > left && sy(g, Math.max(a[1], b[1])) >= top && sy(g, Math.min(a[1], b[1])) <= bottom) first = Math.min(first, x);
    }
  return first;
}

const heightOf = (lines: LabelLine[]) => lines.reduce((v, l) => v + l.size + 4, 0);

export function placeLabels(L: Radial, g: Geo, W: number, measure: Measure): Label[] {
  const out: Label[] = [];
  const u = g.u;
  const put = (m: Mark, lines: LabelLine[], x: number, y: number, align: CanvasTextAlign) => {
    const w = Math.max(...lines.map((l) => measure.width(l.text, l.size, l.weight))) + 6;
    const h = heightOf(lines);
    const bx = clamp(align === "left" ? x : align === "right" ? x - w : x - w / 2, 2, W - w - 2);
    out.push({ id: m.id, dx: bx - sx(g, m.x), dy: y - sy(g, m.y), box: { x: bx, y, w, h }, align, lines });
    return w;
  };
  const title = (m: Mark, max: number, size: number): LabelLine[] => [{ text: measure.cut(m.name, max, size, 650), size, weight: 650 }];
  const counts = (m: Mark, max: number) => {
    for (const per of [9, 2, 1]) {
      const rows = countRows(m.counts!, per);
      if (rows.every((r) => measure.width(r.text, 12, 400) <= max)) return rows;
    }
    return countRows(m.counts!, 1);
  };
  const beside = 2 * (trunkX(g, g.R / 2) - g.R * 0.866 - 6);
  for (const m of L.marks) {
    const x = sx(g, m.x);
    const y = sy(g, m.y);
    const nr = m.nr!;
    const side = m.side! > 0 ? "left" : "right";
    if (m.level === "project" && L.full) {
      if (m.corner === 3 || m.corner === 0) {
        const head = title(m, 220, 15);
        let rows = counts(m, W / 2 - g.nr - 40);
        const left = x + g.nr + 6;
        const top = m.corner === 3 ? y - heightOf(rows) - 5 : y + 6 + heightOf(head);
        /* the label's own inset and a small gap before the trunk */
        const room = trunkAfter(L, g, left, top, top + heightOf(rows)) - left - 9;
        const fits = (text: string) => measure.width(text, 12, 400) <= room;
        if (!rows.every((r) => fits(r.text))) rows = fitRow(m.counts!, fits);
        const lines = [...head, ...rows];
        put(m, lines, left, m.corner === 3 ? y - heightOf(lines) - 5 : y + 6, "left");
      } else {
        const lines = [...title(m, beside, 15), ...counts(m, beside)];
        put(m, lines, x, m.corner === 2 || m.corner === 4 ? y - nr - heightOf(lines) - 3 : y + nr + 3, "center");
      }
    } else if (m.level === "project") {
      const s = m.side!;
      const x0 = sx(g, m.x0!);
      const ry = sy(g, m.row!);
      const room = W / 2 - Math.abs(m.x0!) - 14;
      const rows = countRows(m.counts!, 9);
      const cw = rows.length ? measure.width(rows[0].text, 12, 400) + 12 : 0;
      const nw = put(m, title(m, room, 13), x0 + (m.bare ? s * 4 : 0), m.bare ? ry - 9 : ry - 24, side);
      if (rows.length && nw + cw <= room) put(m, rows, x0 + s * (nw + 6), m.bare ? ry - 8 : ry - 23, side);
      else if (rows.length && cw <= room && m.pitch! >= 46) put(m, rows, x0, ry + 14, side);
    } else if (m.level === "idle" && m.corner !== null) {
      const above = m.corner === 2 || m.corner === 4 || m.corner === 3;
      const line: LabelLine[] = [{ text: measure.cut(m.name, beside, 12, 400), size: 12, weight: 400, dim: true }];
      if (m.corner === 3 || m.corner === 0) put(m, line, x + g.nr + 6, m.corner === 3 ? y - 20 : y + 6, "left");
      else put(m, line, x, above ? y - nr - 19 : y + nr + 3, "center");
    } else if (m.kind === "fold" && L.full) {
      const text = m.name + " more " + (m.count === 1 ? "tree" : "trees");
      put(m, [{ text, size: 12, weight: 400, dim: true }], x + m.side! * 12, y - 8, side);
    } else if (m.kind === "fold") {
      put(m, [{ text: m.name, size: 12, weight: 650 }], x, y - 8, "center");
    } else if (m.level === "tree" && L.full) {
      const room = Math.min(440, W / 2 - Math.abs(m.x0!) - 10);
      const size = m.size! > 1 ? 14 : 12.5;
      put(m, [{ text: measure.cut(m.name, room, size, 500), size, weight: 500 }], sx(g, m.x0!), y - 9 * m.size! * u - (m.size! > 1 ? 20 : 18), side);
    }
  }
  return out;
}

export function paintLabel(ctx: Ctx, l: Label, x: number, y: number, al: number, measure: Measure) {
  const bx = x + l.dx;
  const by = y + l.dy;
  const tx = l.align === "left" ? bx + 3 : l.align === "right" ? bx + l.box.w - 3 : bx + l.box.w / 2;
  let ty = by + 2;
  ctx.globalAlpha = al;
  ctx.lineJoin = "round";
  ctx.strokeStyle = "rgba(11,13,16,.88)";
  ctx.lineWidth = 3.5;
  for (const line of l.lines) {
    ctx.font = font(line.size, line.weight);
    if (line.parts) {
      const total = measure.width(line.text, line.size, line.weight);
      let px = l.align === "left" ? tx : l.align === "right" ? tx - total : tx - total / 2;
      ctx.textAlign = "left";
      line.parts.forEach(([text, cls], i) => {
        if (i) {
          ctx.fillStyle = "#59616c";
          ctx.fillText(SEP, px, ty);
          px += measure.width(SEP, line.size, line.weight);
        }
        ctx.strokeText(text, px, ty);
        ctx.fillStyle = cls === "s" ? "#f0903c" : cls === "q" ? "#9aa4af" : "#3edaec";
        ctx.fillText(text, px, ty);
        px += measure.width(text, line.size, line.weight);
      });
    } else {
      ctx.textAlign = l.align;
      ctx.strokeText(line.text, tx, ty);
      ctx.fillStyle = line.dim ? "#9aa4af" : "#e6e9ee";
      ctx.fillText(line.text, tx, ty);
    }
    ty += line.size + 4;
  }
  ctx.globalAlpha = 1;
}

