import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import { apiFetch } from "../../data/client";
import { parseSnapshot } from "./opsNdjson";
import { createOpsStore, type OpsState, type OpsStore } from "./opsStore";
import { startOpsStream } from "./opsStream";
import { OPS_SNAPSHOT_PATH, type OpsSnapshot } from "./opsTypes";

function useVisible(): boolean {
  const [visible, setVisible] = useState(() => typeof document === "undefined" || document.visibilityState !== "hidden");
  useEffect(() => {
    const onChange = () => setVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", onChange);
    return () => document.removeEventListener("visibilitychange", onChange);
  }, []);
  return visible;
}

type Open = Parameters<typeof startOpsStream>[1];

/**
 * Follows `GET /ops/live` while mounted and visible and returns the store (for the Comet layer)
 * with its state. Hiding aborts the fetch; coming back opens a new one whose first event is a
 * snapshot that replaces everything.
 */
export function useOpsLive(open?: Open, injected?: OpsStore): OpsState & { store: OpsStore } {
  const [own] = useState(() => injected ?? createOpsStore());
  const store = injected ?? own;
  const visible = useVisible();
  useEffect(() => {
    if (!visible) return;
    return startOpsStream({ onEvent: (event) => store.apply(event), onState: (state) => store.setConnection(state) }, open);
  }, [store, visible, open]);
  const state = useSyncExternalStore(store.subscribe, store.getState, store.getState);
  return { ...state, store };
}

export interface OpsSnapshotState {
  snapshot: OpsSnapshot | null;
  loading: boolean;
  error: unknown;
  reload(): void;
}

const defaultFetcher = (path: string): Promise<unknown> => apiFetch<unknown>(path);

/** One `GET /ops/snapshot`, for views that do not need the stream. */
export function useOpsSnapshot(fetcher: (path: string) => Promise<unknown> = defaultFetcher): OpsSnapshotState {
  const [snapshot, setSnapshot] = useState<OpsSnapshot | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<unknown>(null);
  const [tick, setTick] = useState(0);
  useEffect(() => {
    let live = true;
    setLoading(true);
    fetcher(OPS_SNAPSHOT_PATH)
      .then((body) => {
        if (!live) return;
        const parsed = parseSnapshot(body);
        setSnapshot(parsed);
        setError(parsed === null ? new Error("unreadable /ops/snapshot") : null);
      })
      .catch((cause: unknown) => {
        if (live) setError(cause);
      })
      .finally(() => {
        if (live) setLoading(false);
      });
    return () => {
      live = false;
    };
  }, [fetcher, tick]);
  const reload = useCallback(() => setTick((n) => n + 1), []);
  return { snapshot, loading, error, reload };
}
