import type { OpsEvent, OpsItem, OpsSnapshot, OpsStage, OpsTransition } from "./opsTypes";

type Obj = Record<string, unknown>;
const isObj = (value: unknown): value is Obj => typeof value === "object" && value !== null && !Array.isArray(value);
const isStr = (value: unknown): value is string => typeof value === "string";
const isNum = (value: unknown): value is number => typeof value === "number" && Number.isFinite(value);
const optNum = (value: unknown): number | undefined => (isNum(value) ? value : undefined);

function item(value: unknown): OpsItem | null {
  if (!isObj(value) || !isStr(value.id)) return null;
  return {
    id: value.id,
    kind: isStr(value.kind) ? value.kind : "",
    state: isStr(value.state) ? value.state : "",
    age_s: optNum(value.age_s),
    label: isStr(value.label) ? value.label : undefined,
  };
}

function stage(value: unknown): OpsStage | null {
  if (!isObj(value) || !isStr(value.stage)) return null;
  const items = Array.isArray(value.items) ? value.items.map(item).filter((i): i is OpsItem => i !== null) : [];
  return {
    stage: value.stage,
    count: isNum(value.count) ? value.count : items.length,
    oldest_age_s: optNum(value.oldest_age_s),
    items,
  };
}

/** A snapshot body (`GET /ops/snapshot`, or the payload of a live `snapshot` event). `null` when it has no stages. */
export function parseSnapshot(value: unknown): OpsSnapshot | null {
  if (!isObj(value) || !Array.isArray(value.stages)) return null;
  return {
    seq: isNum(value.seq) ? value.seq : 0,
    stages: value.stages.map(stage).filter((s): s is OpsStage => s !== null),
    skeleton: isStr(value.skeleton) ? value.skeleton : undefined,
    skeleton_stale: typeof value.skeleton_stale === "boolean" ? value.skeleton_stale : undefined,
  };
}

function transition(value: unknown): OpsTransition | null {
  if (!isObj(value)) return null;
  if (!isNum(value.seq) || !isStr(value.entity_kind) || !isStr(value.id) || !isStr(value.to) || !isStr(value.at)) return null;
  return {
    seq: value.seq,
    entity_kind: value.entity_kind,
    id: value.id,
    from: isStr(value.from) ? value.from : null,
    to: value.to,
    cause: isStr(value.cause) ? value.cause : null,
    run_id: isStr(value.run_id) ? value.run_id : null,
    at: value.at,
  };
}

/**
 * One NDJSON line as an event, or `null` for anything this shell does not understand. A
 * transition may carry its row flat or under `transition`; a snapshot flat or under `snapshot`.
 */
export function parseOpsEvent(line: string): OpsEvent | null {
  let value: unknown;
  try {
    value = JSON.parse(line);
  } catch {
    return null;
  }
  if (!isObj(value) || !isStr(value.t)) return null;
  switch (value.t) {
    case "snapshot": {
      const snapshot = parseSnapshot(isObj(value.snapshot) ? value.snapshot : value);
      return snapshot === null ? null : { t: "snapshot", snapshot };
    }
    case "transition": {
      const row = transition(isObj(value.transition) ? value.transition : value);
      return row === null ? null : { t: "transition", transition: row };
    }
    case "resync":
      return { t: "resync", seq: isNum(value.seq) ? value.seq : 0 };
    case "heartbeat":
      return { t: "heartbeat" };
    default:
      return null;
  }
}
