// §spec diagramas-vivos §7 piece B: the operation room's root, as pure functions. Five stage circles
// (Inbox, Build, Gate, Queue, Master) in a row and a separate Machine circle, all read from the
// journey (one snapshot plus the transitions after it).
import type { StateKey } from "../common/encoding";
import type { OpsTransition } from "../common/opsTypes";
import { EMPTY_MARKS, markKey, type StaleMarks } from "../alarms/model";
import { stageForName, type Journey, type StageId, type Token } from "../journey/model";

export type RootStageId = "inbox" | "build" | "gate" | "queue" | "master";

export interface RootStageDef {
  id: RootStageId;
  label: string;
  /** The journey stages whose items count in this circle. */
  members: readonly StageId[];
}

export const ROOT_STAGES: readonly RootStageDef[] = [
  { id: "inbox", label: "Inbox", members: ["request", "spec"] },
  { id: "build", label: "Build", members: ["work", "fix"] },
  { id: "gate", label: "Gate", members: ["gate"] },
  { id: "queue", label: "Queue", members: ["merge", "held"] },
  { id: "master", label: "Master", members: ["master", "postgate", "incident"] },
];

/** The circle a journey stage belongs to; `waiting`, `machine` and `other` belong to none. */
export function rootStageOf(stage: StageId): RootStageId | null {
  return ROOT_STAGES.find((s) => s.members.includes(stage))?.id ?? null;
}

/** Whether a stage id names a root circle; the address carries it. */
export const isRootStage = (id: string): id is RootStageId => ROOT_STAGES.some((s) => s.id === id);

/** The post-merge verdict: red holds the queue. `unknown` until the data says anything. */
export type Verdict = "green" | "red" | "unknown";

export interface RootNode {
  id: RootStageId | "machine";
  label: string;
  count: number;
  observed: boolean;
  /** Tokens waiting on the owner. */
  waiting: number;
  stuck: number;
  /** Tokens the daemon marked stale; they count as stuck for the ring and colour. */
  stale: number;
  red: number;
  oldestAgeS: number | null;
  state: StateKey;
  x: number;
  y: number;
  r: number;
  tokens: Token[];
}

export interface RootLink {
  from: RootStageId;
  to: RootStageId;
  /** Items that moved across it since the snapshot. */
  flow: number;
  /** The queue is held: the links into Queue and Master are the blocked ones. */
  blocked: boolean;
  width: number;
}

export interface RootModel {
  nodes: RootNode[];
  machine: RootNode;
  links: RootLink[];
  verdict: Verdict;
  /** Every token that waits on the owner, with the circle it sits in. */
  pending: PendingItem[];
}

export interface PendingItem {
  token: Token;
  stage: RootStageId | "machine" | null;
  /** The daemon's reason when this is here because it is stale or stuck, not because it waits on the owner. */
  stale: string | null;
}

/** Spacing of the flow row and where the shared band sits (scene units). */
export const STAGE_DX = 150;
export const MACHINE_Y = 205;

/** The item count is the circle's primary datum: its size follows it. */
export function radiusFor(count: number): number {
  if (count <= 0) return 14;
  return Math.min(40, 16 + 5 * Math.sqrt(count));
}

export function linkWidth(flow: number): number {
  return 1 + Math.min(Math.max(0, flow), 8) * 0.35;
}

const isRed = (t: Token) => t.state === "red";

const TERMINAL: readonly StateKey[] = ["done", "cancelled"];

/** A token the daemon marked and that is not already waiting on the owner or finished. */
const isAlarmed = (t: Token, marks: StaleMarks): boolean =>
  marks.has(markKey(t.kind, t.id)) && t.state !== "waiting" && !TERMINAL.includes(t.state);

export function buildRoot(journey: Journey, recent: readonly OpsTransition[] = [], marks: StaleMarks = EMPTY_MARKS): RootModel {
  const byStage = new Map<StageId, { tokens: Token[]; count: number; observed: boolean; oldest: number | null }>();
  for (const view of journey.stages) {
    byStage.set(view.def.id, { tokens: view.tokens, count: view.count, observed: view.observed, oldest: view.oldestAgeS });
  }

  const nodeFor = (id: RootStageId | "machine", label: string, members: readonly StageId[], i: number): RootNode => {
    const parts = members.map((m) => byStage.get(m)).filter((p) => p !== undefined);
    const tokens = parts.flatMap((p) => p.tokens);
    const count = parts.reduce((n, p) => n + p.count, 0);
    const waiting = tokens.filter((t) => t.state === "waiting").length;
    const stale = tokens.filter((t) => isAlarmed(t, marks)).length;
    const stuck = tokens.filter((t) => t.state === "stuck" || isAlarmed(t, marks)).length;
    const red = tokens.filter(isRed).length;
    const ages = parts.map((p) => p.oldest).filter((a): a is number => a !== null);
    const state: StateKey =
      waiting > 0 ? "waiting" : red > 0 ? "red" : stuck > 0 ? "stuck" : count > 0 && id !== "inbox" ? "running" : "neutral";
    return {
      id,
      label,
      count,
      observed: parts.some((p) => p.observed),
      waiting,
      stuck,
      stale,
      red,
      oldestAgeS: ages.length === 0 ? null : Math.max(...ages),
      state,
      x: i * STAGE_DX,
      y: id === "machine" ? MACHINE_Y : 0,
      r: radiusFor(count),
      tokens,
    };
  };

  const nodes = ROOT_STAGES.map((def, i) => nodeFor(def.id, def.label, def.members, i));
  const machine = nodeFor("machine", "Machine", ["machine"], 0);

  // Master is red when the post-merge gate or an incident says so; green once it has said anything else.
  const master = nodes[nodes.length - 1];
  const verdict: Verdict = master.red > 0 || byStage.get("incident")?.count ? "red" : master.observed ? "green" : "unknown";
  if (verdict === "red") master.state = "red";

  const groupOf = (name: string | null): RootStageId | null => {
    const id = stageForName(name);
    return id === null ? null : rootStageOf(id);
  };
  const links: RootLink[] = ROOT_STAGES.slice(1).map((def, i) => {
    const from = ROOT_STAGES[i].id;
    const flow = recent.filter((t) => groupOf(t.to) === def.id && groupOf(t.from) === from).length;
    return { from, to: def.id, flow, blocked: verdict === "red" && (def.id === "queue" || def.id === "master"), width: linkWidth(flow) };
  });

  const homeOf = (token: Token): RootStageId | "machine" | null => {
    const home = journey.stages.find((s) => s.tokens.some((t) => t.kind === token.kind && t.id === token.id && s.def.id !== "waiting"));
    return home === undefined ? null : home.def.id === "machine" ? "machine" : rootStageOf(home.def.id);
  };
  const waits: PendingItem[] = journey.awaiting.map((token) => ({ token, stage: homeOf(token), stale: null }));
  // Marked items rise into the list after the owner's own, oldest first; one thing is listed once.
  const listed = new Set(journey.awaiting.map((t) => markKey(t.kind, t.id)));
  const alarmed: PendingItem[] = [];
  for (const view of journey.stages) {
    for (const token of view.tokens) {
      const key = markKey(token.kind, token.id);
      if (listed.has(key) || !isAlarmed(token, marks)) continue;
      listed.add(key);
      alarmed.push({ token, stage: homeOf(token), stale: marks.get(key) ?? null });
    }
  }
  alarmed.sort((a, b) => (b.token.ageS ?? 0) - (a.token.ageS ?? 0));
  const pending = [...waits, ...alarmed];

  return { nodes, machine, links, verdict, pending };
}

/** Tokens past this many in a row fold into one "+k" circle; the ones waiting on the owner stay visible first. */
export const FOLD_MAX = 6;

export function foldTokens(tokens: readonly Token[], max = FOLD_MAX): { shown: Token[]; hidden: number } {
  if (tokens.length <= max) return { shown: [...tokens], hidden: 0 };
  const keep = new Set<Token>(tokens.filter((t) => t.state === "waiting").slice(0, max - 1));
  for (const t of tokens) if (keep.size < max - 1) keep.add(t);
  return { shown: tokens.filter((t) => keep.has(t)), hidden: tokens.length - keep.size };
}
