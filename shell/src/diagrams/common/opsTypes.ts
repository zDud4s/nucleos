/**
 * The wire shapes of `GET /ops/snapshot` and `GET /ops/live` (contract: the header of
 * core/src/ops.rs, written by the ops-stream branch). The parser here is lenient on purpose: a
 * field it does not know is ignored and a malformed row is dropped, never thrown.
 */

export interface OpsItem {
  id: string;
  kind: string;
  state: string;
  /** Seconds in the current state, when the daemon sends it. */
  age_s?: number;
  label?: string;
  /** Why the daemon judges this item stale or stuck (a reason code); absent while within normal. The shell holds no threshold. */
  stale?: string;
}

export interface OpsStage {
  stage: string;
  count: number;
  /** Age in seconds of the oldest item in the stage. */
  oldest_age_s?: number;
  items: OpsItem[];
  /** Why the daemon cannot trust the whole stage (`heavy_unavailable`). */
  stale?: string;
}

export interface OpsSnapshot {
  /** Highest transition seq folded into this snapshot. */
  seq: number;
  stages: OpsStage[];
  /** Fingerprint of the skeleton (states and transitions extracted from the code) this snapshot was built against. */
  skeleton?: string;
  /** True when the daemon knows its extracted skeleton is out of date. */
  skeleton_stale?: boolean;
}

export interface OpsTransition {
  seq: number;
  entity_kind: string;
  id: string;
  from: string | null;
  to: string;
  cause: string | null;
  run_id: string | null;
  /** RFC 3339. */
  at: string;
}

export type OpsEvent =
  | { t: "snapshot"; snapshot: OpsSnapshot }
  | { t: "transition"; transition: OpsTransition }
  | { t: "heartbeat" }
  | { t: "resync"; seq: number };

export type OpsConnection = "connecting" | "live" | "reconnecting";

export const OPS_LIVE_PATH = "/ops/live";
export const OPS_SNAPSHOT_PATH = "/ops/snapshot";
