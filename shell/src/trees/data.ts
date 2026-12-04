import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "../data/client";
import { backgroundCadence } from "../data/poll";
import type { BranchJournal, BriefingReply, TreesOverview } from "./types";

/** How often the Trees screen asks again while it is on screen. */
export const TREES_POLL_MS = 15_000;

/** Query keys, kept beside their hooks: `data/keys.ts` is shared and this slice does not own it. */
export const treeKeys = {
  all: ["trees"] as const,
  overview: ["trees", "overview"] as const,
  briefing: ["trees", "briefing"] as const,
  snapshot: (id: number) => ["trees", "briefing", id] as const,
  journal: (tree: string, branch: string) => ["trees", "journal", tree, branch] as const,
};
const keys = { trees: treeKeys };

/** Every open tree, and the ones finished this week. Polled, slower when the window is hidden. */
export function useTreesOverview() {
  return useQuery({
    queryKey: keys.trees.overview,
    queryFn: () => apiFetch<TreesOverview>("/trees/overview"),
    refetchInterval: backgroundCadence(TREES_POLL_MS),
  });
}

/** The briefing since the last visit. Asked once per shell open: asking stores a snapshot. */
export function useBriefing() {
  return useQuery({
    queryKey: keys.trees.briefing,
    queryFn: () => apiFetch<BriefingReply>("/journal/briefing"),
    retry: false,
    staleTime: Infinity,
    refetchOnWindowFocus: false,
  });
}

/** A past briefing, as it was shown. */
export function useBriefingSnapshot(id: number | null) {
  return useQuery({
    queryKey: keys.trees.snapshot(id ?? -1),
    queryFn: () => apiFetch<BriefingReply>(`/journal/briefing/${id}`),
    enabled: id !== null,
    staleTime: Infinity,
  });
}

/** "Seen": moves the global last visit to the end of the shown window. */
export function useMarkSeen() {
  return useMutation({
    mutationFn: (snapshotId: number) =>
      apiFetch<{ moved: boolean; last_visit: string | null }>("/journal/seen", {
        method: "POST",
        body: JSON.stringify({ snapshot_id: snapshotId }),
      }),
    retry: false,
  });
}

/** The whole journal of one branch, for the Timeline button. */
export function useBranchJournal(tree: string, branch: string, enabled: boolean) {
  return useQuery({
    queryKey: keys.trees.journal(tree, branch),
    queryFn: () =>
      apiFetch<BranchJournal>(`/trees/${encodeURIComponent(tree)}/journal?branch=${encodeURIComponent(branch)}`),
    enabled,
  });
}

/**
 * Authorize: answers the decision with `widen`, which the daemon reads as "add the refused files to
 * the branch's paths" (the route behind `decision_answer`).
 */
export function useAuthorize() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (decisionId: string) =>
      apiFetch<unknown>(`/tree-decisions/${encodeURIComponent(decisionId)}/answer`, {
        method: "POST",
        body: JSON.stringify({ answer: "widen" }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.trees.overview });
    },
  });
}
