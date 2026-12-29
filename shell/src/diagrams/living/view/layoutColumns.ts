// Up to six projects: rows of trees in the side columns, hanging from one trunk per project.
import { bez } from "./draw";
import { clamp, lerp, type Point } from "./base";
import { cornerPt, pack, rowX } from "./geometry";
import type { Active, Marks } from "./marks";
import { foldOf, leaf, treeMark } from "./rows";

interface Block {
  I: Active;
  side: number;
  ids: number[];
  rest: number[];
  want: number;
  k: number | null;
  h: number;
  y0?: number;
}

/** Which trees stand in which column, `W` x `H` being the surface and `ylo`..`yhi` the band of rows. */
function sidesOf(active: Active[], ylo: number, yhi: number) {
  const sides: Record<number, Block[]> = { 1: [], [-1]: [] };
  const withTrees = active.filter((I) => I.p.trees.length);
  const block = (I: Active, side: number, ids: number[], rest: number[]): Block => ({ I, side, ids, rest, k: I.pl.k, want: I.pl.y, h: 0 });
  if (withTrees.length === 1 && (withTrees[0].pl.k === 3 || withTrees[0].pl.k === 0)) {
    const I = withTrees[0];
    const cap = Math.max(4, Math.min(20, 2 * Math.floor((yhi - ylo) / 40)));
    const shown = I.best.length > cap ? I.best.slice(0, cap - 1) : I.best;
    const rest = I.best.slice(shown.length);
    const rows = shown.length + (rest.length ? 1 : 0);
    const right = Math.ceil(rows / 2);
    sides[1].push({ ...block(I, 1, shown.slice(0, right), []), want: 0 });
    sides[-1].push({ ...block(I, -1, shown.slice(right), rest), want: 0 });
    return sides;
  }
  const side = (k: number | null) => (k === 4 || k === 5 ? 1 : k === 1 || k === 2 ? -1 : 0);
  const load = (s: number) => sides[s].reduce((v, b) => v + Math.min(8, b.I.p.trees.length), 0);
  for (const I of [...withTrees].sort((a, b) => Number(side(a.pl.k) === 0) - Number(side(b.pl.k) === 0))) {
    const s = side(I.pl.k) || (load(1) <= load(-1) ? 1 : -1);
    sides[s].push(block(I, s, [], []));
  }
  for (const s of [1, -1]) {
    const list = sides[s].sort((a, b) => a.want - b.want);
    if (!list.length) continue;
    const cap = Math.max(list.length, Math.min(14, Math.floor((yhi - ylo - (list.length - 1) * 20) / 38)));
    const need = list.map((b) => Math.min(b.I.best.length, 9));
    const sum = need.reduce((a, b) => a + b, 0);
    list.forEach((b, i) => {
      const share = sum <= cap ? need[i] : Math.max(1, Math.floor((cap * need[i]) / sum));
      const len = b.I.best.length;
      const take = len > share ? Math.max(share - 1, 0) : len;
      b.ids = b.I.best.slice(0, take);
      b.rest = b.I.best.slice(take);
    });
  }
  return sides;
}

export function layoutColumns(out: Marks, active: Active[], W: number, ylo: number, yhi: number) {
  const g = out.g;
  const sides = sidesOf(active, ylo, yhi);
  for (const s of [1, -1]) {
    const list = sides[s].sort((a, b) => a.want - b.want);
    const rows = list.reduce((v, b) => v + b.ids.length + (b.rest.length ? 1 : 0), 0);
    if (!rows) continue;
    const pitch = clamp((yhi - ylo - (list.length - 1) * 20) / rows, 34, rows > 10 ? 52 : 62);
    for (const b of list) b.h = (b.ids.length + (b.rest.length ? 1 : 0)) * pitch;
    pack(list, ylo, yhi, 20);
    for (const b of list) {
      const { I } = b;
      const p = I.p;
      const items = b.ids.concat(b.rest.length ? [-1] : []);
      const ys = items.map((_, j) => b.y0! + (j + 0.5) * pitch);
      const colX = Math.max(...ys.map((y) => rowX(g, y)));
      const trunkAt = colX - 34;
      const big = pitch >= 48 ? 1.25 : 1;
      const first0 = big > 1 ? 40 : 32;
      const first = ys[0];
      const last = ys[ys.length - 1];
      const end = b.k === 3 || b.k === 0;
      /* from the node out to the trunk */
      let conn: Point[];
      let entry: number;
      if (end) {
        const ey = cornerPt(g, b.k!)[1];
        const d = b.k === 3 ? 1 : -1;
        const x1 = s * (trunkAt - 24);
        /* the trunk of this block, not the rounded arc at the corner's height */
        entry = ey + d * 24;
        conn = [[I.pm.x, ey], ...bez([x1, ey], [x1 + s * 16, ey], [s * trunkAt, ey + d * 8], [s * trunkAt, entry], 10)];
      } else {
        entry = clamp(I.pm.y, first, last);
        const x3 = s * trunkAt;
        const mx = lerp(I.pm.x, x3, 0.55);
        conn = bez([I.pm.x, I.pm.y], [mx, I.pm.y], [mx, entry], [x3, entry], 18);
      }
      const run = (a: number, z: number): Point[] => Array.from({ length: 13 }, (_, i) => [s * trunkAt, lerp(a, z, i / 12)]);
      const lo = Math.min(entry, first);
      const hi = Math.max(entry, last);
      const busy = b.ids.concat(b.rest).some((i) => I.ts[i].state === "working" || I.ts[i].state === "testing");
      out.trunks.push(
        { pk: p.key, pts: conn, busy },
        { pk: p.key, pts: run(lo < entry ? Math.min(entry, lo + 14) : entry, hi > entry ? Math.max(entry, hi - 14) : entry), busy },
      );
      items.forEach((i, j) => {
        const y = ys[j];
        const x0 = s * colX;
        const from = Math.abs(y - entry) < 15 ? entry : y < entry ? y + 14 : y - 14;
        const spur = bez([s * trunkAt, from], [s * trunkAt, lerp(from, y, 0.66)], [s * trunkAt, y], [s * (trunkAt + 20), y], 10).concat([[x0 + s * 10, y]]);
        const way = conn.concat(run(entry, from));
        const extra = { path: way.concat(spur), own: way.length, side: s, row: y, x0, size: big };
        if (i < 0) {
          out.at({ ...foldOf(I, b.rest), ...extra }, [x0 + s * 10, y]);
          return;
        }
        const t = p.trees[i];
        const tm = out.at(treeMark(I, i, extra), [x0 + s * 10, y]);
        const m = t.branches.length;
        const room = W / 2 - Math.abs(x0) - 24;
        const step = m > 1 ? Math.min(20 * big, (room - first0 + 2) / (m - 1)) : 20 * big;
        t.branches.forEach((br, q) => {
          const bx = x0 + s * (first0 + q * step);
          const bm = out.at(
            {
              id: "b:" + t.id + "/" + br.id, level: "branch", kind: "branch", parent: tm.id, pk: p.key, tid: t.id, bid: br.id, name: br.name,
              state: br.state === "stuck" ? "stuck" : br.runs.length ? "working" : "quiet", text: br.text, since: br.since, runs: br.runs, size: big,
              path: [[q ? x0 + s * (first0 + (q - 1) * step) : tm.x, y], [bx, y]],
            },
            [bx, y],
          );
          br.runs.forEach((r, k) =>
            leaf(out, I, t, r, bm, bx + s * ((k % 2) * 8 - (br.runs.length > 1 ? 4 : 0)), y + 12 * big + Math.floor(k / 2) * 8),
          );
        });
        const after = x0 + s * (first0 + Math.max(0, m - 1) * step + (m ? 16 : 0));
        t.runs.forEach((r, k) => leaf(out, I, t, r, tm, after + s * k * 10, y));
      });
    }
  }
}
