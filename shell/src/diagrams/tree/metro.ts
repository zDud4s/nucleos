/**
 * The metro layout as pure data. x is time through ONE log map for the whole screen (same age, same
 * x); y is parallelism: a lane per node, the nearest free one to its parent.
 */
import { logPosition, octilinearVertices, timeX, TIME_MARKS, type Pt } from "../common/encoding";
import type { LaneEvent, TreeNodeModel } from "./model";

export const METRO = { left: 48, width: 640, right: 96, lane: 44, top: 34 } as const;
export const NOW_X = METRO.left + METRO.width;
/** Room a lane keeps around itself before another branch may reuse its row. */
const GAP = 110;
/** Where a fork with no recorded time sits, measured from its parent's. */
const UNTIMED_STEP = 40;

export function xAt(at: number, now: number): number {
  return METRO.left + timeX(now - at, METRO.width);
}

/** True when the fact is older than the map reaches, so it is drawn at the cut. */
export function isCut(at: number | null, now: number): boolean {
  return at !== null && logPosition(now - at) >= 1;
}

export function shortAge(ms: number): string {
  const s = Math.max(0, ms) / 1000;
  if (s < 60) return "now";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86_400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86_400)}d`;
}

export interface Placed {
  node: TreeNodeModel;
  lane: number;
  y: number;
  /** Where the lane leaves its parent, and where it ends (now while live, the merge when merged). */
  forkX: number;
  endX: number;
  /** Where the lane's own node stands: `endX`, or short of it when a merge link climbs back. */
  headX: number;
  parent: Placed | null;
}

export function metroLayout(nodes: TreeNodeModel[], now: number): Placed[] {
  const keys = new Set(nodes.map((n) => n.key));
  const children = new Map<string | null, TreeNodeModel[]>();
  for (const node of nodes) {
    const parent = node.parentKey !== null && keys.has(node.parentKey) ? node.parentKey : null;
    children.set(parent, [...(children.get(parent) ?? []), node]);
  }
  const taken: Array<Array<[number, number]>> = [];
  const free = (lane: number, from: number, to: number) =>
    (taken[lane] ?? []).every(([a, b]) => to + GAP < a || from - GAP > b);
  const nearest = (parent: number, from: number, to: number) => {
    for (let d = 1; ; d++) {
      if (free(parent + d, from, to)) return parent + d;
      if (parent - d > 0 && free(parent - d, from, to)) return parent - d;
    }
  };
  const placed: Placed[] = [];
  const visit = (node: TreeNodeModel, parent: Placed | null) => {
    const known = node.startAt !== null ? xAt(node.startAt, now) : null;
    const forkX = known ?? (parent ? Math.min(parent.forkX + UNTIMED_STEP, NOW_X - UNTIMED_STEP) : METRO.left);
    const endX = Math.max(forkX, node.endAt !== null ? xAt(node.endAt, now) : NOW_X);
    const lane = parent === null ? (taken.length === 0 ? 0 : taken.length) : nearest(parent.lane, forkX, endX);
    (taken[lane] ??= []).push([forkX, endX]);
    const rise = parent === null ? 0 : Math.abs(lane - parent.lane) * METRO.lane;
    const merged = parent !== null && node.state === "done";
    const headX = merged ? Math.max(Math.min(forkX + rise, endX), endX - rise) : endX;
    const item: Placed = { node, lane, y: METRO.top + lane * METRO.lane, forkX, endX, headX, parent };
    placed.push(item);
    const kids = [...(children.get(node.key) ?? [])].sort((a, b) => (a.startAt ?? now) - (b.startAt ?? now));
    for (const child of kids) visit(child, item);
  };
  for (const root of children.get(null) ?? []) visit(root, null);
  return placed;
}

/** Axis ticks (1m / 10m / 1h / 1d), placed by the very map the nodes use, so the axis cannot lie. */
export function axisTicks(now: number): Array<{ label: string; x: number }> {
  return TIME_MARKS.map((mark) => ({ label: mark.label, x: xAt(now - mark.ms, now) }));
}

// ---- "+k" folds ----------------------------------------------------------------------------------

/** Events closer than this on one lane crowd each other. */
export const MIN_SPACING = 36;
/** A fold never sits within this many px of a fork/merge diagonal. */
const DIAGONAL_MARGIN = 14;

export type FoldItem<T> = { kind: "event"; event: T; index: number } | { kind: "ring"; key: string; x: number; hidden: T[] };

/**
 * Folds crowds of 3+ events into one ring ("+k", k = hidden count). The lane's first and last event
 * and the last event of each crowd stay visible, a crowd needs 2+ events to hide, and a crowd near
 * a diagonal (`avoid` x ranges) stays unfolded. Rings in `open` are unfolded by the user.
 */
export function foldEvents<T extends { x: number }>(
  events: T[],
  opts: { avoid: ReadonlyArray<readonly [number, number]>; open: ReadonlySet<string>; laneKey: string },
): Array<FoldItem<T>> {
  const crowds: number[][] = [];
  events.forEach((event, i) => {
    const crowd = crowds[crowds.length - 1];
    if (crowd && event.x - events[crowd[crowd.length - 1]].x < MIN_SPACING) crowd.push(i);
    else crowds.push([i]);
  });
  const near = (x: number) => opts.avoid.some(([a, b]) => x > a - DIAGONAL_MARGIN && x < b + DIAGONAL_MARGIN);
  const out: Array<FoldItem<T>> = [];
  for (const crowd of crowds) {
    const last = crowd[crowd.length - 1];
    const hidden = crowd.filter((i) => i !== 0 && i !== last && i !== events.length - 1);
    const key = `${opts.laneKey}:${hidden[0]}`;
    const fold = crowd.length >= 3 && hidden.length >= 2 && !opts.open.has(key) && !crowd.some((i) => near(events[i].x));
    if (!fold) {
      for (const i of crowd) out.push({ kind: "event", event: events[i], index: i });
      continue;
    }
    if (crowd[0] === 0) out.push({ kind: "event", event: events[0], index: 0 });
    out.push({ kind: "ring", key, x: events[hidden[hidden.length - 1]].x, hidden: hidden.map((i) => events[i]) });
    out.push({ kind: "event", event: events[last], index: last });
  }
  return out;
}

// ---- labels --------------------------------------------------------------------------------------

export interface Rect {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}
export interface Seg {
  a: Pt;
  b: Pt;
}
export interface LabelRequest {
  id: string;
  /** The node the label belongs to; the node never moves. */
  x: number;
  y: number;
  text: string;
  short: string;
}
export interface LabelPlacement {
  id: string;
  /** Text anchor x (the label is centred on it) and baseline y. */
  x: number;
  y: number;
  text: string;
  rect: Rect;
}

const LABEL_H = 10;
const CHAR_W = 5;
/** A label's centre never ends further than this from its node. */
const MAX_SLIDE = 60;
/** Row tops relative to the node (below, above, second row below, second row above) and their cost. */
const ROWS: ReadonlyArray<{ top: number; cost: number }> = [
  { top: 10, cost: 0 },
  { top: -20, cost: 14 },
  { top: 21, cost: 22 },
  { top: -31, cost: 36 },
];

export function labelWidth(text: string): number {
  return text.length * CHAR_W + 4;
}

/** The compact form of a lane label: `gate ✕ 3 tests` -> `✕ 3`, anything else cut short. */
export function shortLabel(label: string): string {
  const gate = /✕\s*(\d+)/.exec(label);
  if (gate) return `✕ ${gate[1]}`;
  return label.length > 9 ? `${label.slice(0, 8)}…` : label;
}

function hitsRect(a: Rect, b: Rect): boolean {
  return a.x0 < b.x1 && a.x1 > b.x0 && a.y0 < b.y1 && a.y1 > b.y0;
}

function hitsSeg(r: Rect, s: Seg): boolean {
  const len = Math.hypot(s.b.x - s.a.x, s.b.y - s.a.y);
  const steps = Math.max(1, Math.ceil(len / 2));
  for (let i = 0; i <= steps; i++) {
    const x = s.a.x + ((s.b.x - s.a.x) * i) / steps;
    const y = s.a.y + ((s.b.y - s.a.y) * i) / steps;
    if (x > r.x0 - 2 && x < r.x1 + 2 && y > r.y0 - 2 && y < r.y1 + 2) return true;
  }
  return false;
}

/**
 * One line under each node by default; when that spot is taken the label slides sideways, takes the
 * other side or a second row (cheapest free spot wins), and only when nothing fits does it shorten.
 * No spot, no label (the node keeps its hover title). Nodes are fixed obstacles and never move.
 */
export function placeLabels(
  requests: ReadonlyArray<LabelRequest>,
  nodes: ReadonlyArray<Rect>,
  segs: ReadonlyArray<Seg>,
  bounds: { min: number; max: number } = { min: 0, max: Infinity },
): Map<string, LabelPlacement | null> {
  const out = new Map<string, LabelPlacement | null>();
  const taken: Rect[] = [];
  const free = (r: Rect) =>
    r.x0 >= bounds.min && r.x1 <= bounds.max && !nodes.some((n) => hitsRect(r, n)) && !taken.some((t) => hitsRect(r, t)) && !segs.some((s) => hitsSeg(r, s));
  const fit = (req: LabelRequest, text: string): LabelPlacement | null => {
    const half = labelWidth(text) / 2;
    let best: { rect: Rect; cost: number } | null = null;
    for (const row of ROWS) {
      for (let dx = -MAX_SLIDE; dx <= MAX_SLIDE; dx += 6) {
        const cost = Math.abs(dx) + row.cost;
        if (best && cost >= best.cost) continue;
        const rect = { x0: req.x + dx - half, x1: req.x + dx + half, y0: req.y + row.top, y1: req.y + row.top + LABEL_H };
        if (free(rect)) best = { rect, cost };
      }
    }
    if (!best) return null;
    return { id: req.id, text, x: (best.rect.x0 + best.rect.x1) / 2, y: best.rect.y1 - 2, rect: best.rect };
  };
  for (const req of [...requests].sort((a, b) => a.x - b.x || a.y - b.y)) {
    const placed = fit(req, req.text) ?? (req.short !== req.text ? fit(req, req.short) : null);
    if (placed) taken.push(placed.rect);
    out.set(req.id, placed);
  }
  return out;
}

// ---- the event layer -------------------------------------------------------------------------------

export type LaneDot<T> =
  | { kind: "event"; key: string; event: T; x: number; label: LabelPlacement | null }
  | { kind: "ring"; key: string; x: number; hidden: T[] };

/** Where a lane's own line starts, after its fork diagonal. */
export function laneStart(item: Placed): Pt {
  const rise = item.parent === null ? 0 : Math.abs(item.y - item.parent.y);
  return { x: Math.min(item.forkX + rise, item.headX), y: item.y };
}

const eventKey = (e: LaneEvent) => `${e.at}:${e.label}`;
const HEAD_HALF = 14;
const HEAD_LABEL_W = 150;
const LANDING_HALF = 24;

/**
 * Every lane's events as dots and "+k" rings, with the labels placed against ALL lanes at once so
 * no label lands on another label, a node or a diagonal.
 */
export function eventLayer(
  placed: ReadonlyArray<Placed>,
  now: number,
  open: ReadonlySet<string>,
): Map<string, Array<LaneDot<LaneEvent & { x: number }>>> {
  const segs: Seg[] = [];
  const nodes: Rect[] = [];
  const box = (x: number, y: number, h: number): Rect => ({ x0: x - h, x1: x + h, y0: y - h, y1: y + h });
  // x ranges of the diagonals that touch each lane (its own fork and merge, and its children's)
  const avoid = new Map<string, Array<[number, number]>>();
  const note = (key: string, a: number, b: number) => avoid.set(key, [...(avoid.get(key) ?? []), [Math.min(a, b), Math.max(a, b)]]);
  for (const p of placed) {
    const start = laneStart(p);
    nodes.push(box(p.headX, p.y, HEAD_HALF));
    const rightEdge = p.headX > NOW_X - 90;
    nodes.push({ x0: rightEdge ? p.headX - HEAD_LABEL_W : p.headX - HEAD_LABEL_W / 2, x1: rightEdge ? p.headX : p.headX + HEAD_LABEL_W / 2, y0: p.y + 12, y1: p.y + 26 });
    if (p.parent !== null) {
      const fork = octilinearVertices({ x: p.forkX, y: p.parent.y }, start);
      for (let i = 1; i < fork.length; i++) segs.push({ a: fork[i - 1], b: fork[i] });
      note(p.node.key, p.forkX, start.x);
      note(p.parent.node.key, p.forkX, start.x);
      if (p.node.state === "done") {
        const merge = octilinearVertices({ x: p.headX, y: p.y }, { x: p.endX, y: p.parent.y });
        for (let i = 1; i < merge.length; i++) segs.push({ a: merge[i - 1], b: merge[i] });
        nodes.push({ x0: p.endX - 36, x1: p.endX + 36, y0: p.parent.y - 18, y1: p.parent.y + 4 });
        note(p.node.key, p.headX, p.endX);
        note(p.parent.node.key, p.headX, p.endX);
      }
    }
  }
  nodes.push(box(NOW_X + 60, placed[0]?.y ?? 0, LANDING_HALF));

  const folded = new Map<string, Array<FoldItem<LaneEvent & { x: number }>>>();
  const requests: LabelRequest[] = [];
  for (const p of placed) {
    const start = laneStart(p);
    const events = p.node.events.map((e) => ({ ...e, x: Math.min(Math.max(xAt(e.at, now), start.x), p.headX) }));
    const items = foldEvents(events, { avoid: avoid.get(p.node.key) ?? [], open, laneKey: p.node.key });
    folded.set(p.node.key, items);
    for (const item of items) {
      if (item.kind === "ring") nodes.push(box(item.x, p.y, 9));
      else {
        nodes.push(box(item.event.x, p.y, 4));
        requests.push({ id: `${p.node.key}|${eventKey(item.event)}`, x: item.event.x, y: p.y, text: item.event.label, short: shortLabel(item.event.label) });
      }
    }
  }
  const labels = placeLabels(requests, nodes, segs, { min: 0, max: NOW_X + METRO.right });
  const out = new Map<string, Array<LaneDot<LaneEvent & { x: number }>>>();
  for (const p of placed) {
    out.set(
      p.node.key,
      (folded.get(p.node.key) ?? []).map((item) =>
        item.kind === "ring"
          ? item
          : { kind: "event", key: eventKey(item.event), event: item.event, x: item.event.x, label: labels.get(`${p.node.key}|${eventKey(item.event)}`) ?? null },
      ),
    );
  }
  return out;
}
