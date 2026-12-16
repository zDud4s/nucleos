// §spec diagramas-vivos D1: the Journey strip's data, as pure functions.
import type { StateKey } from "../common/encoding";
import type { OpsItem, OpsSnapshot, OpsStage, OpsTransition } from "../common/opsTypes";

export type StageId =
  | "request"
  | "spec"
  | "work"
  | "gate"
  | "merge"
  | "master"
  | "postgate"
  | "fix"
  | "held"
  | "incident"
  | "machine"
  | "waiting"
  | "other";

export interface StageDef {
  id: StageId;
  label: string;
  row: "main" | "side";
  /** Horizontal position in stage steps; side stages sit between two columns. */
  col: number;
  /** Stage names the daemon may use. Nouns only: a state word must never move an item. */
  aliases: readonly string[];
  /** The D6 entity a click on the stage opens. */
  entity: string;
  /** The daemon's snapshot code sends it, so it is drawn even unnamed. Any other stage is drawn only once the data names it. */
  daemon?: true;
}

/** How each stage name is placed; which of them are drawn comes from the data (`buildJourney`). */
export const STAGES: readonly StageDef[] = [
  { id: "request", label: "request", row: "main", col: 0, aliases: ["request", "intake", "pedido"], entity: "proposals", daemon: true },
  { id: "spec", label: "spec", row: "main", col: 1, aliases: ["spec", "specs", "planning", "plan"], entity: "specs" },
  { id: "work", label: "work", row: "main", col: 2, aliases: ["work", "run", "runs", "job", "jobs", "tree", "trees"], entity: "runs", daemon: true },
  { id: "gate", label: "gate", row: "main", col: 3, aliases: ["gate", "verify", "verification"], entity: "verify" },
  { id: "merge", label: "merge", row: "main", col: 4, aliases: ["merge", "merge_queue", "vcs", "vcs_requests", "landing"], entity: "vcs_requests", daemon: true },
  { id: "master", label: "master", row: "main", col: 5, aliases: ["master"], entity: "branches" },
  { id: "postgate", label: "postgate", row: "main", col: 6, aliases: ["postgate", "post_merge"], entity: "verify", daemon: true },
  { id: "fix", label: "fix", row: "side", col: 3.5, aliases: ["fix", "correction"], entity: "runs" },
  { id: "held", label: "held", row: "side", col: 4.5, aliases: ["held", "retained"], entity: "vcs_requests", daemon: true },
  { id: "incident", label: "incident", row: "side", col: 5.5, aliases: ["incident", "master_red"], entity: "task_claims", daemon: true },
  { id: "machine", label: "machine", row: "side", col: 1.5, aliases: ["machine"], entity: "runs" },
  // "waiting" is a state word, so it is no alias: only a snapshot stage of that name fills it.
  { id: "waiting", label: "waiting", row: "side", col: 2.5, aliases: [], entity: "proposals" },
];

/** Stages the daemon names that the strip does not know: shown, never hidden. */
export const OTHER_STAGE: StageDef = { id: "other", label: "other", row: "side", col: 0, aliases: [], entity: "runs" };

const norm = (s: string): string => s.toLowerCase().replace(/-/g, "_");

/** The stage a name stands for, or null when it is not a stage name. */
export function stageForName(name: string | null): StageId | null {
  if (name === null) return null;
  const n = norm(name);
  return STAGES.find((s) => s.aliases.includes(n))?.id ?? null;
}

/** Whole words only, so "covered" is neither red nor green. */
const words = (s: string): string[] => s.toLowerCase().split(/[^a-z]+/).filter(Boolean);
const has = (w: string[], ...set: string[]): boolean => set.some((x) => w.includes(x));

export function stateKey(state: string): StateKey {
  const w = words(state);
  if (has(w, "owner", "approval", "decision", "approve") || state.toLowerCase() === "awaiting") return "waiting";
  if (has(w, "stuck", "stalled")) return "stuck";
  if (has(w, "fail", "failed", "red", "error")) return "red";
  if (has(w, "queued", "queue", "waiting", "awaiting", "blocked", "held", "slot", "dependency", "pending", "suspect")) return "neutral";
  if (has(w, "running", "working", "verifying", "merging", "active")) return "running";
  if (has(w, "done", "merged", "landed", "ok", "green")) return "done";
  if (has(w, "cancelled", "superseded", "abandoned")) return "cancelled";
  return "neutral";
}

export type Cause = "approval" | "decision" | "slot" | "queue" | "held" | "dependency" | "stuck";

/** Why a token is stopped, in one word; null when it is not stopped. */
export function causeWord(state: string, cause: string | null = null): Cause | null {
  const key = stateKey(state);
  if (key !== "waiting" && key !== "stuck" && key !== "neutral") return null;
  const w = [...words(state), ...words(cause ?? "")];
  if (has(w, "approval", "approve")) return "approval";
  if (has(w, "decision", "owner")) return "decision";
  if (key === "waiting") return "decision";
  if (key === "stuck") return "stuck";
  if (has(w, "slot")) return "slot";
  if (has(w, "held", "retained")) return "held";
  if (has(w, "dependency", "depends", "blocked")) return "dependency";
  if (has(w, "queue", "queued")) return "queue";
  return null;
}

export interface Token {
  id: string;
  /** The daemon's entity kind (`run`, `job`, `vcs`…): says which page a token opens. */
  kind: string;
  label: string;
  state: StateKey;
  cause: Cause | null;
  ageS: number | null;
}

export interface StageView {
  def: StageDef;
  /** False when neither the snapshot nor a transition names the stage: drawn grey, without a number. */
  observed: boolean;
  count: number;
  oldestAgeS: number | null;
  /** Owner-waiting first, then stuck, then the rest; oldest first within each. */
  tokens: Token[];
}

export interface Journey {
  stages: StageView[];
  awaiting: Token[];
}

interface Held {
  item: OpsItem;
  cause: string | null;
}

interface Bucket {
  observed: boolean;
  count: number;
  oldest: number | null;
  items: Held[];
}

const TERMINAL: readonly StateKey[] = ["done", "cancelled"];
const RANK: Partial<Record<StateKey, number>> = { waiting: 0, stuck: 1 };

/**
 * The strip from one snapshot plus the transitions that arrived after it (the store does not
 * rewrite its snapshot). One thing (same kind and id) listed by two stages is one token, and so is
 * a parked merge the daemon reports twice (the vcs request and its `land-owner-*` decision).
 */
export function buildJourney(snapshot: OpsSnapshot | null, recent: readonly OpsTransition[] = []): Journey {
  const buckets = new Map<StageId, Bucket>();
  const bucket = (id: StageId): Bucket => {
    let b = buckets.get(id);
    if (b === undefined) {
      b = { observed: false, count: 0, oldest: null, items: [] };
      buckets.set(id, b);
    }
    return b;
  };
  for (const stage of snapshot?.stages ?? []) {
    const id = stage.stage === "waiting" ? "waiting" : (stageForName(stage.stage) ?? "other");
    addStage(bucket(id), stage);
  }

  // Ids are only unique within a kind (run 5 and vcs_request 5 are different things).
  const find = (id: string, kind?: string): { stage: StageId; index: number } | null => {
    for (const [stage, b] of buckets) {
      const index = b.items.findIndex((h) => h.item.id === id && (kind === undefined || h.item.kind === kind));
      if (index >= 0) return { stage, index };
    }
    return null;
  };
  const take = (at: { stage: StageId; index: number }): Held => {
    const b = bucket(at.stage);
    b.count = Math.max(0, b.count - 1);
    const [held] = b.items.splice(at.index, 1);
    // Every remaining item is listed, so their own ages say which is oldest.
    if (b.count <= b.items.length) b.oldest = null;
    return held;
  };
  const put = (stage: StageId, held: Held): void => {
    const b = bucket(stage);
    b.observed = true;
    b.count += 1;
    b.items.push(held);
  };

  // The daemon's "waiting" stage lists again what other stages hold. One kind and id is one token,
  // and the copy in any other known stage wins: it says where the thing is.
  // Done before the transitions, so that each of them moves or ends the only copy.
  const seen = new Map<string, Held>();
  const rank = (id: StageId): number => (id === "waiting" ? 2 : id === "other" ? 1 : 0);
  const knownFirst = [...buckets].sort(([a], [b]) => rank(a) - rank(b));
  for (const [stage, b] of knownFirst) {
    for (let index = 0; index < b.items.length; ) {
      const { item } = b.items[index];
      const key = `${item.kind} ${item.id}`;
      const kept = seen.get(key);
      if (kept === undefined) {
        seen.set(key, b.items[index]);
        index += 1;
        continue;
      }
      const dropped = take({ stage, index }).item;
      // The wait, and with it the cause, survives even when only the dropped copy says so.
      if (stateKey(dropped.state) === "waiting" && stateKey(kept.item.state) !== "waiting") {
        kept.item = { ...kept.item, state: dropped.state };
      }
    }
  }

  for (const row of recent) {
    const target = stageForName(row.to);
    const at = find(row.id, row.entity_kind);
    if (at === null) {
      if (row.from === null && target !== null) {
        put(target, { item: { id: row.id, kind: row.entity_kind, state: "", age_s: 0 }, cause: row.cause });
      }
      continue;
    }
    if (target === null && TERMINAL.includes(stateKey(row.to))) {
      take(at);
      continue;
    }
    const held = take(at);
    // Entering a stage, the cause says why it waits there; without one the stage name is all there is.
    const state = target === null ? row.to : (row.cause ?? row.to);
    put(target ?? at.stage, { item: { ...held.item, state }, cause: row.cause });
  }

  const ids = new Set([...buckets.values()].flatMap((b) => b.items.map((h) => h.item.id)));
  for (const [stage, b] of buckets) {
    for (let index = b.items.length - 1; index >= 0; index -= 1) {
      const match = /^land-owner-(.+)$/.exec(b.items[index].item.id);
      if (match === null || !ids.has(match[1])) continue;
      take({ stage, index });
      const other = find(match[1]);
      if (other === null) continue;
      const held = bucket(other.stage).items[other.index];
      if (stateKey(held.item.state) !== "waiting") held.item = { ...held.item, state: "awaiting_owner" };
    }
  }

  const awaiting: Token[] = [];
  const named = STAGES.filter((s) => s.daemon || buckets.get(s.id)?.observed);
  const defs = buckets.get("other")?.items.length ? [...named, OTHER_STAGE] : named;
  const stages = defs.map((def): StageView => {
    const b = buckets.get(def.id);
    const tokens = (b?.items ?? []).map(toToken).sort(byUrgency);
    // A run awaiting approval sits in its own stage and in "waiting": one thing, listed once.
    awaiting.push(...tokens.filter((t) => t.state === "waiting" && !awaiting.some((a) => a.kind === t.kind && a.id === t.id)));
    const oldest = Math.max(b?.oldest ?? -1, ...tokens.map((t) => t.ageS ?? -1));
    return {
      def,
      observed: b?.observed ?? false,
      count: b?.count ?? 0,
      oldestAgeS: oldest < 0 || (b?.count ?? 0) === 0 ? null : oldest,
      tokens,
    };
  });
  return { stages, awaiting };
}

function addStage(b: Bucket, stage: OpsStage): void {
  b.observed = true;
  b.count += stage.count;
  if (stage.oldest_age_s !== undefined) b.oldest = Math.max(b.oldest ?? 0, stage.oldest_age_s);
  b.items.push(...stage.items.map((item) => ({ item, cause: null })));
}

function toToken({ item, cause }: Held): Token {
  const waits = item.kind === "decision" || item.id.startsWith("land-owner-");
  const state = waits ? "waiting" : stateKey(item.state);
  return {
    id: item.id,
    kind: item.kind,
    label: item.label ?? item.id,
    state,
    cause: waits ? "decision" : causeWord(item.state, cause),
    ageS: item.age_s ?? null,
  };
}

function byUrgency(a: Token, b: Token): number {
  return (RANK[a.state] ?? 2) - (RANK[b.state] ?? 2) || (b.ageS ?? 0) - (a.ageS ?? 0);
}

/** One short word on a logarithmic scale of units. */
export function formatAge(seconds: number): string {
  if (seconds < 60) return "now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h`;
  return `${Math.floor(seconds / 86400)}d`;
}
