/** The poller's reads, through the shell's client and sharing the app's query cache. */
import type { QueryClient, QueryKey } from "@tanstack/react-query";
import { apiFetch, isApiRefusal, isApiUnavailable } from "../../../data/client";
import { LIVE_LIST_LIMIT, type RunSearchResult } from "../../../data/fleet";
import { keys } from "../../../data/keys";
import { jobQuery } from "../../tree/data";
import type { Read, RingIo } from "./contract";
import type { RawJournalTree, RawRun, RawTree, RawUnit } from "./raw";

/** A failure as the short word the feed shows. */
export function word(error: unknown): string {
  if (isApiRefusal(error)) return `HTTP ${error.status}`;
  if (isApiUnavailable(error)) return error.kind === "token" ? "no token" : "down";
  return error instanceof Error ? error.name : "failed";
}

/** One request to the daemon, given up after `seconds`; a failure is thrown as its short word. */
export async function ask<T>(path: string, seconds: number, body?: unknown): Promise<T> {
  const signal = AbortSignal.timeout(seconds * 1000);
  const init: RequestInit = body
    ? { method: "POST", body: JSON.stringify(body), headers: { "Content-Type": "application/json" }, signal }
    : { signal };
  try {
    return await apiFetch<T>(path, init);
  } catch (error) {
    throw new Error(signal.aborted ? "no answer" : word(error));
  }
}

export function daemonIo(client: QueryClient): RingIo {
  /** Read through the cache: a page that already holds a recent enough answer is not asked twice. */
  async function shared<T>(queryKey: QueryKey, queryFn: () => Promise<T>, maxAge: number): Promise<Read<T>> {
    try {
      const data = await client.fetchQuery({ queryKey, queryFn, staleTime: maxAge * 1000, retry: false });
      return { data, at: (client.getQueryState(queryKey)?.dataUpdatedAt ?? Date.now()) / 1000 };
    } catch (error) {
      throw error instanceof Error && !isApiRefusal(error) && !isApiUnavailable(error) ? error : new Error(word(error));
    }
  }
  const own = async <T>(data: Promise<T>): Promise<Read<T>> => ({ data: await data, at: Date.now() / 1000 });
  const units = (body: object, seconds: number) => ask<{ units: RawUnit[] }>("/verify/queue", seconds, body).then((r) => r.units);

  return {
    queue: () => own(units({ limit: 200 }, 30)),
    runs: () => shared(keys.runs.live, () => ask<RunSearchResult[]>(`/runs?live=true&limit=${LIVE_LIST_LIMIT}`, 30), 4),
    history: (worktree) => {
      const body: { include_finished: boolean; limit: number; worktree?: string } = { include_finished: true, limit: 200 };
      if (worktree) body.worktree = worktree.startsWith("\\\\?\\") ? worktree : `\\\\?\\${worktree.replace(/\//g, "\\")}`;
      return own(units(body, 60));
    },
    journal: (maxAge) =>
      shared(
        keys.trees.all,
        () => ask<{ trees: RawJournalTree[] }>("/journal/trees", 120).then((r) => r.trees),
        maxAge,
      ) as Promise<Read<RawJournalTree[]>>,
    tree: (id) => {
      const query = jobQuery(id);
      return shared(query.queryKey, query.queryFn, 3) as unknown as Promise<Read<RawTree>>;
    },
    // What a run belongs to does not change, so a cached detail serves unless it is being checked again.
    run: (id, again) => shared(keys.runs.detail(Number(id)), () => ask<RawRun>(`/runs/${id}`, 60), again ? 0 : 300),
    specs: () => own(ask<{ path: string; title?: string | null }[]>("/specs", 30)),
  };
}
