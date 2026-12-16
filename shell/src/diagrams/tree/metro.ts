/**
 * The metro layout as pure data. x is time through ONE log map for the whole screen (same age, same
 * x); y is parallelism: a lane per node, the nearest free one to its parent.
 */
import { logPosition, timeX } from "../common/encoding";
import type { TreeNodeModel } from "./model";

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

/** Labels that fit: the first and last event always, the ones between when they do not collide. */
export function labelledEvents<T extends { x: number }>(events: T[], headX: number): Set<T> {
  const out = new Set<T>();
  let lastX = -Infinity;
  events.forEach((event, i) => {
    const edge = i === 0 || i === events.length - 1;
    if (edge || (event.x - lastX >= 80 && headX - event.x >= 110)) {
      out.add(event);
      lastX = event.x;
    }
  });
  return out;
}
