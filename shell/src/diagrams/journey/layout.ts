// §spec diagramas-vivos D1: where stages sit and the octilinear links between them.
import { octilinearVertices, type Pt } from "../common/encoding";
import { stageForName, stateKey, type Journey, type StageId, type StageView } from "./model";
import type { OpsTransition } from "../common/opsTypes";

export const STEP = 150;
export const NODE_W = 130;
export const MAIN_Y = 140;
export const SIDE_Y = 390;
/** Centre of a stage circle, from the top of its node. */
export const CIRCLE_CY = 40;
export const AWAITING_R = 36;
export const AWAITING_SIZE = 110;
export const WIDTH = 6 * STEP + NODE_W;
export const HEIGHT = SIDE_Y + 220;
export const AWAITING_AT: Pt = { x: WIDTH / 2, y: AWAITING_SIZE / 2 };

export function nodePosition(view: StageView): Pt {
  return { x: view.def.col * STEP, y: view.def.row === "main" ? MAIN_Y : SIDE_Y };
}

export function circleCentre(view: StageView): Pt {
  const at = nodePosition(view);
  return { x: at.x + NODE_W / 2, y: at.y + CIRCLE_CY };
}

/** Area grows with the count; the floor keeps the number legible. */
export function radiusFor(count: number): number {
  return Math.min(34, Math.max(14, 9 * Math.sqrt(count)));
}

export interface Link {
  key: string;
  points: Pt[];
  blocked: boolean;
}

/** Octilinear corners in either direction (the shared helper only goes left to right). */
function between(a: Pt, b: Pt): Pt[] {
  return b.x >= a.x ? octilinearVertices(a, b) : octilinearVertices(b, a).reverse();
}

const MAIN: readonly StageId[] = ["request", "spec", "work", "gate", "merge", "master", "postgate"];
/** Side stage and the main stage it hangs from. */
const BRANCHES: readonly [StageId, StageId][] = [
  ["gate", "fix"],
  ["merge", "held"],
  ["postgate", "incident"],
];

/** A branch leaves its stage sideways and drops in the gap between two columns. */
function branch(from: Pt, to: Pt): Pt[] {
  const side = to.x > from.x ? 1 : -1;
  return [from, { x: to.x - side * 10, y: from.y }, { x: to.x, y: from.y + 10 }, to];
}

export function stageLinks(journey: Journey): Link[] {
  const at = (id: StageId) => circleCentre(journey.stages.find((s) => s.def.id === id)!);
  const red = journey.stages.some((s) => s.def.id === "incident" && s.count > 0);
  const main = MAIN.slice(1).map((to, i) => ({
    key: `${MAIN[i]}>${to}`,
    points: [at(MAIN[i]), at(to)],
    blocked: red && to === "master",
  }));
  const side = BRANCHES.map(([from, to]) => ({ key: `${from}>${to}`, points: branch(at(from), at(to)), blocked: false }));
  return [...main, ...side];
}

/** From a stage to the awaiting circle; a side stage first climbs its gap to the main row. */
export function pullPoints(view: StageView): Pt[] {
  const from = circleCentre(view);
  if (view.def.row === "main") return between(from, AWAITING_AT);
  const up = { x: from.x, y: MAIN_Y + CIRCLE_CY };
  return [from, ...between(up, AWAITING_AT)];
}

export function pullLinks(journey: Journey): Link[] {
  return journey.stages
    .filter((s) => s.def.id !== "other" && s.tokens.some((t) => t.state === "waiting"))
    .map((s) => ({ key: `${s.def.id}>awaiting`, points: pullPoints(s), blocked: false }));
}

/** The drawn path a transition travels, or null when no drawn link stands for it. */
export function cometPoints(journey: Journey, row: OpsTransition): Pt[] | null {
  const holder = journey.stages.find((s) => s.tokens.some((t) => t.id === row.id));
  const to = stageForName(row.to);
  if (to === null) {
    if (stateKey(row.to) !== "waiting" || holder === undefined || holder.def.id === "other") return null;
    return pullPoints(holder);
  }
  const from = stageForName(row.from);
  if (from === null || from === to) return null;
  const links = stageLinks(journey);
  const forward = links.find((l) => l.key === `${from}>${to}`);
  if (forward !== undefined) return forward.points;
  const back = links.find((l) => l.key === `${to}>${from}`);
  if (back !== undefined) return [...back.points].reverse();
  if (MAIN.includes(from) && MAIN.includes(to)) {
    const end = (id: StageId) => circleCentre(journey.stages.find((s) => s.def.id === id)!);
    return [end(from), end(to)];
  }
  return null;
}
