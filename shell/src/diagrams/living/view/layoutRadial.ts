// The overview: the daemon in the middle, projects on the hexagon, their work outside it.
import type { LivingData, LivingTop } from "../types";
import { D, clamp, lerp, type Point } from "./base";
import { countsOf, treeState } from "./counts";
import { cornerPt, CORNERS, LOGO, streamPoint, type Geo } from "./geometry";
import { layoutColumns } from "./layoutColumns";
import { layoutLines } from "./layoutLines";
import { Marks, type Active, type Radial } from "./marks";
import type { Order } from "./order";
import { RANK } from "./rows";

export interface Surface {
  W: number;
  H: number;
}

type Loose = Omit<LivingTop, "kind"> & { kind: LivingTop["kind"]; count?: number; names?: string[] };

/** One scale for the whole logo: as large as the height and the two side columns allow. Sets `g`. */
function scaleLogo(g: Geo, { W, H }: Surface) {
  const R = Math.max(120, 0.62 * Math.min((H - 68) / (2 * (1 + LOGO.node)), (W / 2 - 262) / 1.04));
  g.R = R;
  g.cx = W / 2;
  g.cy = Math.max(38 + R * (1 + LOGO.node), H / 2 + 4);
  g.cy = Math.min(g.cy, H - 30 - R * (1 + LOGO.node));
  g.core = R * LOGO.core * 0.85;
  g.nr = R * LOGO.node * 0.82;
  g.u = clamp(Math.min(W / 1440, H / 900), 0.85, 1.3);
}

type Place = Active["pl"];

/* corners first, the rest evenly on the edges between */
function placesOf(g: Geo, keys: string[], activeKeys: Set<string>, full: boolean, n: number) {
  const place = new Map<string, Place>();
  const free: number[] = [];
  const ks = full ? CORNERS[n] : [3, 4, 5, 0, 1, 2];
  const cornerOrder = ks.concat([0, 3, 4, 2, 5, 1].filter((k) => !ks.includes(k)));
  keys.slice(0, 6).forEach((key, i) => {
    const [x, y] = cornerPt(g, cornerOrder[i]);
    place.set(key, { x, y, k: cornerOrder[i], r: g.nr });
  });
  for (let i = keys.length; i < 6; i++) free.push(cornerOrder[i]);
  const extra = keys.slice(6);
  const edges = [3, 4, 2, 1, 5, 0]; /* edge e joins corner e and e + 1 */
  edges
    .map((_, i) => extra.filter((__, j) => j % 6 === i))
    .forEach((list, i) =>
      list.forEach((key, j) => {
        const a = cornerPt(g, edges[i]);
        const b = cornerPt(g, (edges[i] + 1) % 6);
        const m = LOGO.node + 0.05;
        const t = m + ((j + 0.5) / list.length) * (1 - 2 * m);
        const most = ((g.R * (1 - 2 * m)) / list.length) * 0.42;
        const on = activeKeys.has(key);
        place.set(key, { x: lerp(a[0], b[0], t), y: lerp(a[1], b[1], t), k: null, r: Math.min(most * 1.1, g.R * (on ? 0.068 : 0.04)) * (on ? 1 : 0.8) });
      }),
    );
  return { place, free };
}

/* agents outside every tree sit on the project's stream */
function onStream(out: Marks, I: Active) {
  const { g } = out;
  const { p, pm, mine } = I;
  mine.forEach((x, i) => {
    const k = mine.length;
    const uu = k === 1 ? 0.5 : 0.24 + (0.48 * i) / (k - 1);
    const m = out.at(
      { id: "x:" + x.id, level: "top", kind: x.kind, parent: pm.id, pk: p.key, name: x.name, hint: x.hint, state: "working", since: x.since, u: uu },
      streamPoint(g, [pm.x, pm.y], uu),
    );
    x.subs.forEach((s, j) => {
      const a = streamPoint(g, [pm.x, pm.y], uu - 0.02);
      const b = streamPoint(g, [pm.x, pm.y], uu + 0.02);
      let nx = a[1] - b[1];
      let ny = b[0] - a[0];
      const len = Math.hypot(nx, ny) || 1;
      nx /= len;
      ny /= len;
      const off = (j % 2 ? -1 : 1) * (15 + Math.floor(j / 2) * 10) * g.u;
      const q: Point = [m.x + nx * off, m.y + ny * off];
      out.at({ id: "x:" + s.id, level: "sub", kind: "sub", parent: m.id, pk: p.key, name: s.name, state: "working", since: s.since, path: [[m.x, m.y], q] }, q);
    });
  });
}

/* agents with no project: a short stream of their own, between two corners */
function looseStreams(out: Marks, loose: Loose[]) {
  const { g } = out;
  loose.forEach((x, i) => {
    const a = (60 + (i - (loose.length - 1) / 2) * 16) * D;
    const node: Point = [Math.cos(a) * g.R * 0.6, Math.sin(a) * g.R * 0.6];
    const m = out.at(
      { id: "x:" + x.id, level: "top", kind: x.kind, parent: "daemon", pk: null, name: x.name, hint: x.hint, state: "working", since: x.since, u: 1, count: x.count || 0, names: x.names || null },
      node,
    );
    x.subs.forEach((c, j) => {
      const q: Point = [node[0] + (j - (x.subs.length - 1) / 2) * 12 * g.u, node[1] + 17 * g.u];
      out.at({ id: "x:" + c.id, level: "sub", kind: "sub", parent: m.id, pk: null, name: c.name, state: "working", since: c.since, path: [node, q] }, q);
    });
  });
}

export function layoutRadial(data: LivingData, g: Geo, surface: Surface, order: Order): Radial {
  const { W, H } = surface;
  const projects = order.sort(data.projects);
  const top = data.top.filter((x) => x.kind !== "master");
  const topOf = new Map(projects.map((p) => [p.key, top.filter((x) => x.project === p.key)]));
  const active = projects.filter((p) => p.trees.length || topOf.get(p.key)!.length);
  const idle = projects.filter((p) => !active.includes(p));
  let loose: Loose[] = top.filter((x) => !active.some((p) => p.key === x.project));
  /* checks that belong to no project are one stream with a number, not a fan of anonymous dots */
  const checks = loose.filter((x) => x.kind === "test");
  if (checks.length > 1) {
    const since = checks.map((x) => x.since).filter((t): t is number => !!t);
    loose = loose.filter((x) => x.kind !== "test").concat({
      id: "loose", kind: "test", name: checks.length + " checks", project: null, subs: [], count: checks.length,
      names: checks.map((x) => x.name), since: since.length ? Math.min(...since) : null,
    });
  }
  const full = active.length <= 6;
  scaleLogo(g, surface);
  const ylo = -g.cy + 84;
  const yhi = H - g.cy - 46;

  const out = new Marks(g);
  const master = data.top.find((x) => x.kind === "master") ?? null;
  out.add({ id: "daemon", level: "daemon", x: 0, y: 0, parent: null, state: "working", name: "Daemon", kind: "daemon", testing: master });

  const { place, free } = placesOf(g, active.concat(idle).map((p) => p.key), new Set(active.map((p) => p.key)), full, active.length);

  const infos: Active[] = [];
  for (const p of active) {
    const pl = place.get(p.key)!;
    const mine = topOf.get(p.key)!;
    const ts = p.trees.map(treeState);
    const c = countsOf([p], mine);
    const running = c.agents + c.testing + c.sessions;
    const pm = out.at(
      {
        id: "p:" + p.key, level: "project", kind: "project", parent: "daemon", pk: p.key, name: p.name, counts: c, quiet: p.quiet, corner: pl.k, nr: pl.r,
        state: running || ts.some((x) => x.tests) ? "working" : "quiet", stuck: c.stuck > 0, run: running + (p.key === "nucleos" && master ? 1 : 0),
      },
      [pl.x, pl.y],
    );
    const best = p.trees
      .map((_, i) => i)
      .sort((a, b) => RANK[ts[a].state] - RANK[ts[b].state] || (p.trees[b].since || 0) - (p.trees[a].since || 0) || a - b);
    const I: Active = { p, pm, pl, mine, ts, best };
    infos.push(I);
    onStream(out, I);
  }

  if (full) layoutColumns(out, infos, W, ylo, yhi);
  else layoutLines(out, infos, W, ylo, yhi);
  looseStreams(out, loose);

  for (const p of idle) {
    const pl = place.get(p.key)!;
    out.at({ id: "i:" + p.key, level: "idle", kind: "idle", parent: "daemon", pk: p.key, name: p.name, state: "quiet", corner: pl.k, nr: pl.r }, [pl.x, pl.y]);
  }
  return { marks: out.marks, by: out.by, sectors: active, full, trunks: out.trunks, free, total: countsOf(active, top) };
}
