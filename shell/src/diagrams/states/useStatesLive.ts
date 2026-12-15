import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "../../data/client";

/** The window (hours) whose transitions thicken the edges. */
export const LIVE_HOURS = 24;

export interface LiveInstance {
  id: string;
  state: string;
  /** Seconds since its last transition; `null` when the log's timestamp is unreadable. */
  age_s: number | null;
  cause: string;
}

export interface LiveEntity {
  /** The `entity_kind` the log uses (`run`, `vcs_request`, …). */
  kind: string;
  /** The tables whose machine this entity draws. */
  tables: string[];
  /** Every state the log has ever shown; a machine state outside it is "nunca observado". */
  observed: string[];
  counts: { state: string; count: number }[];
  edges: { from: string; to: string; count: number }[];
  instances: LiveInstance[];
}

/** `GET /projects/{id}/map/states/live`. */
export interface StatesLive {
  hours: number;
  seq: number;
  entities: LiveEntity[];
}

export interface PathStep {
  seq: number;
  at: string;
  from: string | null;
  to: string;
  cause: string;
  run_id: number | null;
}

/** The live layer; keyed under `map` so invalidating the map refreshes it too. */
export function useStatesLive(projectId: string | null) {
  return useQuery({
    queryKey: ["projects", projectId ?? "", "map", "states", "live", LIVE_HOURS] as const,
    queryFn: () =>
      apiFetch<StatesLive>(
        `/projects/${encodeURIComponent(projectId ?? "")}/map/states/live?hours=${LIVE_HOURS}`,
      ),
    enabled: projectId !== null && projectId !== "",
    refetchInterval: 10_000,
  });
}

/** The steps one instance walked; asked only once an instance is selected. */
export function useInstancePath(projectId: string | null, kind: string | null, id: string | null) {
  return useQuery({
    queryKey: ["projects", projectId ?? "", "map", "states", "path", kind, id] as const,
    queryFn: () =>
      apiFetch<PathStep[]>(
        `/projects/${encodeURIComponent(projectId ?? "")}/map/states/path?kind=${encodeURIComponent(
          kind ?? "",
        )}&id=${encodeURIComponent(id ?? "")}`,
      ),
    enabled: projectId !== null && projectId !== "" && kind !== null && id !== null,
  });
}

/** The entity whose machine lives in `table`, if the log's vocabulary names one. */
export function entityForTable(live: StatesLive | undefined, table: string): LiveEntity | undefined {
  const entities = live?.entities;
  if (!Array.isArray(entities)) return undefined;
  return entities.find((e) => e.tables.includes(table));
}

/** "3 min", "2 h", "5 d": the age in state, one unit. */
export function formatAge(seconds: number | null): string {
  if (seconds === null) return "—";
  if (seconds < 60) return `${seconds} s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} h`;
  return `${Math.floor(seconds / 86400)} d`;
}

/** Stroke width of an edge: 1 for none, growing with the log of the count, capped. */
export function edgeWidth(count: number): number {
  if (count <= 0) return 1;
  return Math.min(1 + Math.log2(count + 1) * 1.2, 8);
}
