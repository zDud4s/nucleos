// The metro over time: which lines are shown, how old, how far apart.
import { GREY, clamp } from "./base";
import type { Fold, Lane, Metro, Model } from "./metro";
import { ticksOf, timeAxis } from "./metroAxis";
import { drawnLanes, placeBadges } from "./metroLanes";
import { clip, lastOf, metroModel, RANGES, rankLane, testingNow, when } from "./metroModel";
import type { Shapes } from "./shapes";
import type { Engine } from "./state";

/** The clock of the picture: it runs on between feeds, and stands still with the picture. */
export const nowOf = (e: Engine) => e.clock + (e.stale || e.still.matches ? 0 : (performance.now() - e.got) / 1000);

function foldLine(folded: Lane[], next: number, now: number): Fold {
  const n = (f: (l: Lane) => unknown) => folded.filter(f).length;
  const counts: [number, string][] = [
    [n((l) => l.stuck), "stuck"],
    [n((l) => l.running && !testingNow(l, now)), "running"],
    [n((l) => testingNow(l, now)), "testing"],
    [n((l) => !l.done && !l.stuck && !l.running), "quiet"],
    [n((l) => l.done && !l.agent), "finished"],
    [n((l) => l.done && l.agent), "agents"],
  ];
  const state = counts.filter((x) => x[0]).map((x) => x[0] + " " + x[1]).join(" · ");
  return { key: "fold", fold: true, name: "+" + folded.length + " more", items: folded, next, state, y: 0, xa: 0, end: 0 };
}

/** Most relevant first; what does not fit is one line that says what it holds. */
function chosen(model: Extract<Model, { trunk: Lane }>, cap: number, ws: number | null, wanted: number) {
  const ranked = model.lanes
    .filter((l) => !ws || !l.done || l.t1! >= ws)
    .sort((a, b) => rankLane(a, model.now) - rankLane(b, model.now) || lastOf(b) - lastOf(a));
  const older = model.lanes.length - ranked.length;
  const size = ranked.length > cap ? cap - 1 : cap;
  const pages = Math.max(1, Math.ceil(ranked.length / size));
  const page = Math.max(0, wanted) % pages;
  if (model.level === "project" && ranked.length > size) {
    const fresh = ranked.filter((l) => l.ended).slice(0, 2).filter((l) => ranked.indexOf(l) >= size);
    for (const l of fresh) ranked.splice(ranked.indexOf(l), 1);
    ranked.splice(size - fresh.length, 0, ...fresh);
  }
  const taken = ranked.slice(page * size, (page + 1) * size);
  return { taken, folded: ranked.filter((l) => !taken.includes(l)), older, page, pages };
}

export function layoutMetro(e: Engine): Metro | null {
  const model = metroModel(e.data, e.view, nowOf(e), e.partial);
  if (!model) return null;
  const empty: Shapes = { nodes: new Map(), lines: new Map() };
  if (model.level === "none")
    return {
      model, lanes: [], ticks: [], parts: [], shapes: empty, fold: null, gap: 0, x0: 0, x1: 0, labelW: 0, axisY: 0, top: 0,
      axis: null, older: 0, page: 0, pages: 1, trunkY: 0, names: [], notes: [],
    };
  const one = model.level === "branch";
  const top = 92;
  const axisY = e.H - 56;
  const gapMin = 40;
  const room = axisY - 24 - top;
  const cap = Math.max(2, Math.min(11, Math.floor(room / gapMin)));
  const range = one ? "all" : e.view.range || "24h";
  const ws = RANGES[range] ? model.now - RANGES[range] : null;
  model.ws = ws;
  const { taken, folded, older, page, pages } = chosen(model, cap, ws, e.view.page || 0);
  const list = taken.map((l) => clip(l, ws));
  const n = list.length + (folded.length ? 1 : 0);
  const trunk = clip(model.trunk, ws);
  if (model.level === "project") trunk.t0 = Math.min(model.now, ...list.map((l) => l.t0 ?? model.now));
  const gap = one ? Math.min(230, room * 0.5) : clamp(room / Math.max(1, n + 0.4), gapMin, 76);
  const trunkY = Math.min(axisY - 30, Math.round((top + axisY) / 2 + (n * gap) / 2));
  for (const l of list) if (l.ended) l.state = l.state.trim() + " " + when(l.t1!, model.now);
  const widest = Math.max(0, ...list.concat(trunk).map((l) => Math.max(e.measure.width(l.name, 13, 600), e.measure.width(l.state || "", 12, 400))));
  const labelW = clamp(widest + 8, 150, Math.min(290, e.W * 0.24));
  const x0 = list.concat(trunk).some((l) => l.pre) ? 56 : 40;
  const x1 = Math.round(e.W - labelW - 28);
  /* the axis belongs to what is drawn: a folded line never stretches it */
  const axis = timeAxis({ ...model, lanes: list, trunk }, x0, x1);

  /* walking outwards, the most relevant sits nearest the main line, children by their parent */
  const keys = new Set(list.map((l) => l.key));
  const parentOf = (l: Lane) => (l.parent && keys.has(l.parent) ? l.parent : null);
  const order: Lane[] = [];
  const walk = (p: string | null) =>
    list.filter((l) => parentOf(l) === p).forEach((l) => {
      order.push(l);
      walk(l.key);
    });
  walk(null);
  const yOf = new Map([[trunk.key, trunkY]]);
  order.forEach((l, i) => yOf.set(l.key, trunkY - gap * (i + 1)));
  const fold = folded.length ? foldLine(folded, (page + 1) % pages, model.now) : null;
  if (fold) fold.y = trunkY - gap * (order.length + 1);

  const lanes = drawnLanes({ list, trunk, order, yOf, X: axis.X, x0, x1, trunkY });
  placeBadges(lanes, axis.X, x1);

  const shapes: Shapes = { nodes: new Map(), lines: new Map() };
  for (const l of lanes) {
    shapes.nodes.set(l.key, { x: l.fall.length ? l.xb : l.end, y: l.fall.length ? l.py : l.y, r: 6, rgb: l.rgb });
    if (l.agent && !l.pre) l.stem = [[l.xa, l.py], [l.xa, l.y]];
    shapes.lines.set(l.key, { pts: l.pts, rgb: l.rgb, a: 0.75, w: l.trunk ? 3 : 2.2 });
  }
  if (fold) {
    fold.xa = x1 - 90;
    fold.end = x1;
    shapes.lines.set("fold", { pts: [[fold.xa, fold.y], [x1, fold.y]], rgb: GREY, a: 0.5, w: 1.5 });
  }
  const ticks = ticksOf(axis, model.now, x1, (s) => e.measure.width(s, 12, 400));
  return { model, lanes, fold, gap, x0, x1, labelW, axisY, top, axis, older, page, pages, parts: axis.parts, ticks, shapes, trunkY, names: [], notes: [] };
}
