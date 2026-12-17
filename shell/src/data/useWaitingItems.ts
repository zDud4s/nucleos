import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";
import { POLL } from "./poll";
import type { WaitingItemsEnvelope } from "./waiting-items";

/** One line of "Handled today": `GET /waiting/handled`. */
export interface WaitingHandledItem {
  id: string;
  type: string;
  title: string;
  /** What was done, in the past tense. */
  past: string;
  /** RFC 3339. */
  answered_at: string;
  group: { key: string; label: string } | null;
  reopenable: boolean;
}

export interface WaitingHandledEnvelope {
  v: 1;
  items: WaitingHandledItem[];
}

/** RFC 3339 instant of the start of the local day containing `now`. */
export function startOfLocalDay(now: Date = new Date()): string {
  return new Date(now.getFullYear(), now.getMonth(), now.getDate()).toISOString();
}

/** The unified queue, polled like the rest of the queue. */
export function useWaitingItems() {
  return useQuery({
    queryKey: keys.waiting.items,
    queryFn: () => apiFetch<WaitingItemsEnvelope>("/waiting/items"),
    refetchInterval: POLL.queue,
    placeholderData: keepPreviousData,
  });
}

/** What has been handled since the start of the local day (at most 50, newest first). */
export function useWaitingHandled(since: string = startOfLocalDay()) {
  return useQuery({
    queryKey: keys.waiting.handled(since),
    queryFn: () => apiFetch<WaitingHandledEnvelope>(`/waiting/handled?since=${encodeURIComponent(since)}`),
    refetchInterval: POLL.queue,
    placeholderData: keepPreviousData,
  });
}
