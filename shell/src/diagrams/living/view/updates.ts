// What changes the picture: a new feed, a new route, a new size.
import type { LivingData, LivingFeed, LivingRoute } from "../types";
import { unmark } from "./base";
import { freshness, normalRoute, sameRoute } from "./chrome";
import { placeLabels } from "./labels";
import { layoutRadial } from "./layoutRadial";
import { layoutMetro } from "./metroLayout";
import { settle } from "./motion";
import { chainOf } from "./pointer";
import { afterChange, beforeChange, runningSet } from "./pulses";
import { radialShapes } from "./radial";
import type { Engine } from "./state";

export function setHover(e: Engine, id: string | null) {
  e.hover = id;
  e.chain = id && e.L ? chainOf(e, id) : null;
}

export function rebuild(e: Engine) {
  if (!e.data || !e.W) return;
  const next = layoutRadial(e.data, e.g, e, e.order);
  const sig = JSON.stringify([e.W, e.H, next.marks.map((m) => [m.id, m.name, m.state, m.run, Math.round(m.x), Math.round(m.y), m.counts])]);
  e.L = next;
  if (e.view.project) e.M = layoutMetro(e);
  if (sig === e.labelSig) return;
  e.labelSig = sig;
  e.labels = placeLabels(next, e.g, e.W, e.measure);
  if (e.hover && !next.by.has(e.hover)) setHover(e, null);
  else if (e.hover) e.chain = chainOf(e, e.hover);
}

/** One new state of the world: what started or finished travels along its way. */
export function takeFeed(e: Engine, feed: LivingFeed) {
  e.clock = feed.now;
  e.got = performance.now();
  e.age = feed.age;
  e.isDown = feed.down;
  e.sources = feed.sources;
  freshness(e);
  if (!feed.data) return;
  const data = unmark(feed.data, feed.now) as LivingData;
  /* the feed has no age until the trees are read: what it holds before is only the first look */
  const partial = feed.age === null;
  const first = !e.data;
  const waiting = first && !!e.view.project;
  const filled = !!e.data && e.partial && !partial;
  if (filled) e.running = null; /* what was merely not read yet did not just start */
  const next = runningSet(data);
  const gone = first || filled ? [] : beforeChange(e, next);
  e.data = data;
  e.partial = partial;
  rebuild(e);
  afterChange(e, next, gone);
  if (partial) e.running = null;
  if (waiting && e.L) settle(e, 1);
}

const shapesNow = (e: Engine) => (e.view.project ? e.M?.shapes : e.L ? radialShapes(e) : undefined);

/** Moving between the radial picture and the metro. */
export function takeRoute(e: Engine, route: LivingRoute) {
  const next = normalRoute(route);
  if (sameRoute(next, e.view)) return;
  const from = e.data && !e.still.matches ? shapesNow(e) : undefined;
  const fromMetro = !!e.view.project;
  e.view = next;
  setHover(e, null);
  e.mhover = null;
  e.M = e.view.project && e.data && e.W ? layoutMetro(e) : null;
  const to = shapesNow(e);
  e.trans = from && to ? { from, to, t0: performance.now(), ms: 800, fromMetro, toMetro: !!e.view.project } : null;
}

export function takeSize(e: Engine, W: number, H: number, DPR: number) {
  e.W = W;
  e.H = H;
  e.DPR = DPR;
  e.labelSig = "";
  e.cur.clear();
  e.trans = null;
  e.pulses = [];
  rebuild(e);
}
