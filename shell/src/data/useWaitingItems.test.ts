import { renderHook, waitFor } from "@testing-library/react";
import { createElement, type ReactNode } from "react";
import { QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("./client", async (original) => ({
  ...(await original<typeof import("./client")>()),
  apiFetch: daemon.apiFetch,
}));

import { createAppQueryClient } from "../app/queryClient";
import { keys } from "./keys";
import { POLL } from "./poll";
import { startOfLocalDay, useWaitingHandled, useWaitingItems } from "./useWaitingItems";

function setup() {
  const client = createAppQueryClient();
  const wrapper = ({ children }: { children: ReactNode }) =>
    createElement(QueryClientProvider, { client }, children);
  return { client, wrapper };
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

describe("startOfLocalDay", () => {
  it("is local midnight of the given day, as an RFC 3339 instant", () => {
    const noon = new Date(2026, 11, 14, 12, 30, 15);
    const since = startOfLocalDay(noon);
    expect(new Date(since).getTime()).toBe(new Date(2026, 11, 14, 0, 0, 0, 0).getTime());
    expect(since).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/);
  });
});

describe("useWaitingItems", () => {
  it("reads GET /waiting/items and polls at the queue's pace", async () => {
    daemon.apiFetch.mockResolvedValue({ v: 1, items: [] });
    const { client, wrapper } = setup();
    const { result } = renderHook(() => useWaitingItems(), { wrapper });

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/waiting/items");
    expect(result.current.data).toEqual({ v: 1, items: [] });

    const query = client.getQueryCache().find({ queryKey: keys.waiting.items });
    expect(query?.observers[0]?.options.refetchInterval).toBe(POLL.queue);
  });
});

describe("useWaitingHandled", () => {
  it("passes the start of the day as `since`", async () => {
    daemon.apiFetch.mockResolvedValue({ v: 1, items: [] });
    const since = "2026-12-14T00:00:00.000Z";
    const { wrapper } = setup();
    const { result } = renderHook(() => useWaitingHandled(since), { wrapper });

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith(`/waiting/handled?since=${encodeURIComponent(since)}`);
  });

  it("sits under the waiting key, so one invalidation refreshes both lists", () => {
    expect(keys.waiting.items.slice(0, 1)).toEqual(keys.waiting.all);
    expect(keys.waiting.handled("x").slice(0, 1)).toEqual(keys.waiting.all);
  });
});
