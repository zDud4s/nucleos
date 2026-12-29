/** The living feed's own reads, through the shell's authenticated client and the app's query cache. */
import type { QueryClient, QueryKey } from "@tanstack/react-query";
import { openStream } from "../../../data/client";
import { keys } from "../../../data/keys";
import type { ProjectSummary } from "../../../data/system";
import { startFleetStream, type StreamHandlers } from "../../../fleet/stream";
import { ask, word } from "../../ring/data/io";
import type { LivingRunDetail, LivingRunRow } from "./raw";

export interface FleetHandlers {
  onEvent: StreamHandlers["onEvent"];
  /** Why the stream is not being followed. */
  onError(error: string): void;
}

export interface LivingIo {
  projects(): Promise<string[]>;
  runs(): Promise<LivingRunRow[]>;
  run(id: string): Promise<LivingRunDetail>;
  tree(id: string): Promise<{ project_id?: string | null }>;
  /** Follows the live fleet until the returned function is called. */
  fleet(handlers: FleetHandlers): () => void;
}

export function livingIo(client: QueryClient): LivingIo {
  const cached = <T>(queryKey: QueryKey, queryFn: () => Promise<T>, maxAge: number) =>
    client.fetchQuery({ queryKey, queryFn, staleTime: maxAge * 1000, retry: false });
  return {
    projects: () =>
      cached(keys.projects.all, () => ask<ProjectSummary[]>("/projects", 30), 55).then((rows) => rows.map((p) => String(p.project_id))),
    runs: () => ask<LivingRunRow[]>("/runs?limit=100", 30),
    // The same entry the ring reads; slow, so whatever is already there serves.
    run: (id) => cached(keys.runs.detail(Number(id)), () => ask<LivingRunDetail>(`/runs/${id}`, 60), 300),
    tree: (id) => ask<{ project_id?: string | null }>(`/trees/${id}`, 60),
    fleet: ({ onEvent, onError }) => {
      let why = "no answer";
      return startFleetStream(
        {
          onEvent,
          onState: (state) => {
            if (state === "reconnecting") onError(why);
          },
        },
        (path, signal) =>
          openStream(path, signal).catch((error: unknown) => {
            why = word(error);
            throw error;
          }),
      );
    },
  };
}
