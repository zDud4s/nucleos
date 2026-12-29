// More than six projects: one row per project; its trees are the dots along its line.
import { bez } from "./draw";
import { clamp, type Point } from "./base";
import { treeRuns } from "./counts";
import { pack, rowX } from "./geometry";
import type { Active, Marks } from "./marks";
import { foldOf, leaf, RANK, treeMark } from "./rows";

function sidesOf(rows: Active[], R: number) {
  const sides: Record<number, Active[]> = { 1: [], [-1]: [] };
  for (const I of rows) if (Math.abs(I.pl.x) > R * 0.06) sides[I.pl.x > 0 ? 1 : -1].push(I);
  for (const I of rows) if (Math.abs(I.pl.x) <= R * 0.06) sides[sides[1].length <= sides[-1].length ? 1 : -1].push(I);
  /* even the columns out from the end nearest the other side */
  for (const [a, z] of [[1, -1], [-1, 1]])
    while (sides[a].length > sides[z].length + 1) {
      const i = sides[a].reduce((best, I, j) => (Math.abs(I.pl.x) < Math.abs(sides[a][best].pl.x) ? j : best), 0);
      sides[z].push(sides[a].splice(i, 1)[0]);
    }
  return sides;
}

export function layoutLines(out: Marks, active: Active[], W: number, ylo: number, yhi: number) {
  const g = out.g;
  const sides = sidesOf(active, g.R);
  for (const s of [1, -1]) {
    const list = sides[s].sort((a, b) => a.pl.y - b.pl.y || s * (a.pl.x - b.pl.x));
    if (!list.length) continue;
    const pitch = clamp((yhi - ylo + 20) / list.length, 30, 74);
    const blocks = list.map((I) => ({ I, want: I.pl.y * 1.15, h: pitch, y0: 0 }));
    pack(blocks, ylo - 16, yhi + 10, 0);
    for (const b of blocks) {
      const { I } = b;
      const p = I.p;
      const y = b.y0 + pitch / 2;
      const x0 = s * rowX(g, y);
      const from: Point = [I.pm.x, I.pm.y];
      const len = Math.hypot(...from) || 1;
      const reach = Math.min(70, Math.abs(x0 - from[0]) * 0.45);
      const conn = bez(from, [from[0] + (from[0] / len) * reach, from[1] + (from[1] / len) * reach * 0.6], [x0 - s * 56, y], [x0, y], 24);
      const room = W / 2 - Math.abs(x0) - 18;
      const fit = Math.max(1, Math.floor((room - 8) / 16));
      const shown = I.best.length > fit ? I.best.slice(0, fit - 2) : I.best;
      const rest = I.best.slice(shown.length);
      const ids = shown.slice().sort((a, b) => RANK[I.ts[a].state] - RANK[I.ts[b].state] || a - b);
      /* a project with no trees: the line ends at its name, never in a bare stub */
      const bare = !ids.length && !rest.length;
      const lineEnd = x0 + s * (bare ? -4 : 10 + Math.max(0, ids.length - 1) * 16 + (rest.length ? 34 : 0));
      out.trunks.push({ pk: p.key, pts: conn.concat([[lineEnd, y]]), busy: I.pm.run! > 0 || I.pm.state === "working" });
      Object.assign(I.pm, { row: y, x0, side: s, pitch, bare });
      ids.forEach((i, j) => {
        const t = p.trees[i];
        const x = x0 + s * (10 + j * 16);
        const tm = out.at(treeMark(I, i, { path: conn.concat([[x, y]]), own: conn.length, side: s, size: 0.6 }), [x, y]);
        const ag = treeRuns(t).filter((r) => r.kind === "agent");
        ag.forEach((r, k) => leaf(out, I, t, r, tm, x + (k - (ag.length - 1) / 2) * Math.min(6, 14 / ag.length), y + 9));
      });
      if (rest.length) {
        const x = x0 + s * (10 + ids.length * 16 + 14);
        out.at({ ...foldOf(I, rest), path: conn.concat([[x, y]]), own: conn.length, side: s }, [x, y]);
      }
    }
  }
}
