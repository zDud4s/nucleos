/** Server reads of the blocking graph. Mounted only while the panel is open. */
import { keepPreviousData, useQueries, useQuery } from "@tanstack/react-query";

import { apiFetch } from "../../data/client";
import { POLL } from "../../data/poll";
import type { TreeJob } from "../../diagrams/tree/data";
import type { AfterLink, BlockingResponse, OverviewTree } from "./blockingModel";

export function useBlocking() {
  const blocking = useQuery({
    queryKey: ["waiting", "blocking"] as const,
    queryFn: () => apiFetch<BlockingResponse>("/waiting/blocking"),
    refetchInterval: POLL.queue,
    placeholderData: keepPreviousData,
  });
  const touchesTrees = blocking.data?.items.some((i) => i.tree_id !== null || i.decision_ids.length > 0) ?? false;
  const overview = useQuery({
    queryKey: ["waiting", "blocking", "trees"] as const,
    queryFn: () => apiFetch<{ trees: OverviewTree[] }>("/trees/overview"),
    refetchInterval: POLL.trees,
    enabled: touchesTrees,
    retry: false,
  });
  const trees = overview.data?.trees ?? [];
  // Only the job itself says which tree it waits behind; a waiting job is still "open".
  const jobs = useQueries({
    queries: trees
      .filter((t) => t.state === "open")
      .map((t) => ({
        queryKey: ["waiting", "blocking", "job", t.id] as const,
        queryFn: () => apiFetch<TreeJob>(`/trees/${encodeURIComponent(t.id)}`),
        refetchInterval: POLL.trees,
        retry: false,
      })),
  });
  const after: AfterLink[] = jobs.flatMap(({ data }) =>
    data?.waiting_after?.tree ? [{ tree: data.id, after: data.waiting_after.tree }] : [],
  );
  return { blocking, trees, after, treesFailed: overview.isError || jobs.some((j) => j.isError) };
}
