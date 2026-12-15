// §spec diagramas-vivos D5: the three queues that serialise the machine (heavy broker, verify
// units, merge queue), folded from the ops snapshot, the live transitions and the heavy status.
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import { stageForName, stateKey } from "../journey/model";
import type { StateKey } from "../common/encoding";

export type QueueKind = "verify" | "merge";

export interface Unit {
  id: string;
  label: string;
  state: StateKey;
  ageS: number | null;
  /** Smaller is more urgent; null when the daemon did not say. */
  priority: number | null;
  /** Why it came back from running to the queue; null when it did not. */
  returned: string | null;
}

export interface Lane {
  running: Unit[];
  /** In claim order: priority first when known, otherwise the daemon's order. */
  queued: Unit[];
}

export interface HeavyStatus {
  total: number;
  occupied: number;
  queued: number;
  locks: Array<{ hash: string; worktree: string; acquired: number | null; alive: boolean }>;
}

type Obj = Record<string, unknown>;
const isObj = (v: unknown): v is Obj => typeof v === "object" && v !== null && !Array.isArray(v);
const num = (v: unknown): number | null => (typeof v === "number" && Number.isFinite(v) ? v : null);

/** `GET /ops/heavy` (heavy.py `status-json`), read leniently. Null when it says nothing usable. */
export function parseHeavy(body: unknown): HeavyStatus | null {
  if (!isObj(body)) return null;
  const slots = isObj(body.slots) ? body.slots : {};
  const total = num(slots.total) ?? num(body.capacity);
  if (total === null) return null;
  const free = num(slots.free);
  const occupied = free === null ? (num(body.held_weight) ?? 0) : total - free;
  const locks = Array.isArray(body.locks) ? body.locks.filter(isObj) : [];
  return {
    total,
    occupied: Math.max(0, occupied),
    queued: num(body.queue) ?? 0,
    locks: locks.map((l, i) => ({
      hash: typeof l.hash === "string" ? l.hash : String(i),
      worktree: typeof l.worktree === "string" ? l.worktree : "",
      acquired: num(l.acquired),
      alive: l.alive !== false,
    })),
  };
}

/** `priority` per item id, from a raw snapshot body (the shared parser does not carry it). */
export function parsePriorities(body: unknown): ReadonlyMap<string, number> {
  const out = new Map<string, number>();
  if (!isObj(body) || !Array.isArray(body.stages)) return out;
  for (const stage of body.stages) {
    if (!isObj(stage) || !Array.isArray(stage.items)) continue;
    for (const item of stage.items) {
      if (!isObj(item) || typeof item.id !== "string") continue;
      const priority = num(item.priority);
      if (priority !== null) out.set(item.id, priority);
    }
  }
  return out;
}

export function kindOfEntity(entityKind: string): QueueKind | null {
  if (/verify/i.test(entityKind)) return "verify";
  if (/vcs|merge/i.test(entityKind)) return "merge";
  return null;
}

/** The word under the return path, from the transition's cause (exit 75 / 76 / infra / ...). */
export function returnReason(cause: string | null): string {
  const c = (cause ?? "").toLowerCase();
  if (/queue_timeout|queue timeout|(^|\D)75(\D|$)/.test(c)) return "queue timeout (75)";
  if (/stall|(^|\D)76(\D|$)/.test(c)) return "stall (76)";
  if (c.includes("infra")) return "infra";
  if (/interrupt|restart/.test(c)) return "daemon restart";
  if (c.includes("moved_target")) return "target moved";
  return c === "" ? "requeued" : c.replace(/_/g, " ");
}

/** The states that occupy a place in a lane; anything else (finished, refused...) is not drawn. */
function place(state: StateKey, raw: string): "running" | "queued" | null {
  if (state === "running" || state === "stuck") return "running";
  if (state === "waiting") return "queued";
  return /queued|pending|held|blocked|waiting|suspect|slot|dependency/i.test(raw) ? "queued" : null;
}

interface Entry {
  id: string;
  label: string;
  raw: string;
  ageS: number | null;
  returned: string | null;
}

export function buildLanes(
  snapshot: OpsSnapshot | null,
  recent: readonly OpsTransition[] = [],
  priorities: ReadonlyMap<string, number> = new Map(),
): Record<QueueKind, Lane> {
  const entries: Record<QueueKind, Map<string, Entry>> = { verify: new Map(), merge: new Map() };
  for (const stage of snapshot?.stages ?? []) {
    const id = stageForName(stage.stage);
    const kind: QueueKind | null = id === "gate" ? "verify" : id === "merge" ? "merge" : null;
    if (kind === null) continue;
    for (const item of stage.items) {
      entries[kind].set(item.id, {
        id: item.id,
        label: item.label ?? `${item.kind} ${item.id}`.trim(),
        raw: item.state,
        ageS: item.age_s ?? null,
        returned: null,
      });
    }
  }
  for (const row of recent) {
    const kind = kindOfEntity(row.entity_kind);
    if (kind === null || (snapshot !== null && row.seq <= snapshot.seq)) continue;
    const before = entries[kind].get(row.id);
    const backToQueue = row.from !== null && stateKey(row.from) === "running" && /queued/i.test(row.to);
    entries[kind].set(row.id, {
      id: row.id,
      label: before?.label ?? `${row.entity_kind} ${row.id}`,
      raw: row.to,
      ageS: 0,
      returned: backToQueue ? returnReason(row.cause) : null,
    });
  }
  const lane = (map: Map<string, Entry>): Lane => {
    const out: Lane = { running: [], queued: [] };
    for (const e of map.values()) {
      const state = stateKey(e.raw);
      const at = place(state, e.raw);
      if (at === null) continue;
      out[at].push({ id: e.id, label: e.label, state, ageS: e.ageS, priority: priorities.get(e.id) ?? null, returned: e.returned });
    }
    // Stable: units without a priority keep the daemon's order.
    out.queued.sort((a, b) => (a.priority ?? Number.MAX_SAFE_INTEGER) - (b.priority ?? Number.MAX_SAFE_INTEGER));
    return out;
  };
  return { verify: lane(entries.verify), merge: lane(entries.merge) };
}
