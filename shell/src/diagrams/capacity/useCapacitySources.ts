import { useEffect, useState } from "react";
import { apiFetch } from "../../data/client";
import { OPS_SNAPSHOT_PATH } from "../common/opsTypes";
import { parseHeavy, parsePriorities, type HeavyStatus } from "./model";

export const OPS_HEAVY_PATH = "/ops/heavy";
export const POLL_MS = 5000;

export type Fetcher = (path: string) => Promise<unknown>;

const defaultFetcher: Fetcher = (path) => apiFetch<unknown>(path);

export interface CapacitySources {
  /** Null until read, and when the route does not answer. */
  heavy: HeavyStatus | null;
  priorities: ReadonlyMap<string, number>;
}

/** Polls the broker status and the queue priorities while mounted. */
export function useCapacitySources(fetcher: Fetcher = defaultFetcher): CapacitySources {
  const [heavy, setHeavy] = useState<HeavyStatus | null>(null);
  const [priorities, setPriorities] = useState<ReadonlyMap<string, number>>(() => new Map());
  useEffect(() => {
    let live = true;
    const read = () => {
      if (document.visibilityState === "hidden") return;
      fetcher(OPS_HEAVY_PATH)
        .then((body) => live && setHeavy(parseHeavy(body)))
        .catch(() => live && setHeavy(null));
      fetcher(OPS_SNAPSHOT_PATH)
        .then((body) => live && setPriorities(parsePriorities(body)))
        .catch(() => undefined);
    };
    read();
    const timer = setInterval(read, POLL_MS);
    return () => {
      live = false;
      clearInterval(timer);
    };
  }, [fetcher]);
  return { heavy, priorities };
}
