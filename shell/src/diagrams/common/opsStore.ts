import type { OpsConnection, OpsEvent, OpsSnapshot, OpsTransition } from "./opsTypes";

/** A transition older than this when it arrives is catch-up, not news: it never fires a comet. */
export const COMET_FRESH_MS = 10_000;
const RECENT_CAP = 200;

export interface OpsState {
  snapshot: OpsSnapshot | null;
  /** Newest last. */
  recent: OpsTransition[];
  connection: OpsConnection;
  /** Highest seq applied (snapshot or transition); -1 before the first snapshot. */
  seq: number;
}

type Listener = () => void;
type TransitionListener = (row: OpsTransition) => void;

export interface OpsStore {
  getState(): OpsState;
  subscribe(listener: Listener): () => void;
  /** Subscribes to REAL transition events only (see {@link COMET_FRESH_MS}). */
  onTransition(listener: TransitionListener): () => void;
  apply(event: OpsEvent): void | "resync";
  setConnection(state: OpsConnection): void;
  /** Replaces the snapshot from `GET /ops/snapshot` without touching the live seq bookkeeping. */
  setSnapshot(snapshot: OpsSnapshot): void;
}

export function createOpsStore(now: () => number = Date.now): OpsStore {
  let state: OpsState = { snapshot: null, recent: [], connection: "connecting", seq: -1 };
  const listeners = new Set<Listener>();
  const transitionListeners = new Set<TransitionListener>();
  const set = (next: OpsState) => {
    state = next;
    for (const listener of [...listeners]) listener();
  };

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    onTransition(listener) {
      transitionListeners.add(listener);
      return () => void transitionListeners.delete(listener);
    },
    setConnection(connection) {
      if (connection !== state.connection) set({ ...state, connection });
    },
    setSnapshot(snapshot) {
      set({ ...state, snapshot });
    },
    apply(event) {
      switch (event.t) {
        case "heartbeat":
          return;
        case "resync":
          // The daemon lost our place: forget it, and the reconnect's first event is a snapshot.
          set({ ...state, snapshot: null, recent: [], seq: -1 });
          return "resync";
        case "snapshot":
          // A snapshot (first, or after a reconnect) is state, never news: no comet from it.
          set({ ...state, snapshot: event.snapshot, seq: event.snapshot.seq, recent: [] });
          return;
        case "transition": {
          const row = event.transition;
          // Nothing to attach it to before a snapshot; a duplicate or older seq is already folded in.
          if (state.snapshot === null || row.seq <= state.seq) return;
          const recent = [...state.recent, row].slice(-RECENT_CAP);
          set({ ...state, recent, seq: row.seq });
          const age = now() - Date.parse(row.at);
          if (Number.isFinite(age) && age <= COMET_FRESH_MS) {
            for (const listener of [...transitionListeners]) listener(row);
          }
          return;
        }
      }
    },
  };
}
