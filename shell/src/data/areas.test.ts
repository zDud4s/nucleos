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
import {
  gainLabel,
  useArea,
  useAreas,
  useKeepAreaRow,
  useRemoveAreaRow,
  useSetAgentArea,
  type AreaRowView,
  type AreaSummary,
} from "./areas";

function setup() {
  const client = createAppQueryClient();
  const wrapper = ({ children }: { children: ReactNode }) =>
    createElement(QueryClientProvider, { client }, children);
  return { client, wrapper };
}

function row(over: Partial<AreaRowView> = {}): AreaRowView {
  return {
    id: 1,
    title: "A principle",
    body: "Prefer small steps.",
    trial: false,
    source: "study",
    evidence: null,
    trial_started_at: null,
    shown_count: 0,
    outcome_count: 0,
    green_count: 0,
    exam: null,
    ...over,
  };
}

const summary: AreaSummary = {
  slug: "coding",
  display_name: "Coding",
  permanent: 2,
  trial: 1,
  agents: 3,
  study_in_flight: false,
  last_study_at: null,
};

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockResolvedValue(undefined);
});

describe("areas data layer", () => {
  it("useAreas reads GET /areas", async () => {
    daemon.apiFetch.mockResolvedValue([summary]);
    const { wrapper } = setup();
    const { result } = renderHook(() => useAreas(), { wrapper });
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/areas");
    expect(result.current.data).toEqual([summary]);
  });

  it("useArea reads the slug and waits while the slug is null", async () => {
    const { wrapper } = setup();
    renderHook(() => useArea(null), { wrapper });
    expect(daemon.apiFetch).not.toHaveBeenCalled();
    daemon.apiFetch.mockResolvedValue({ slug: "coding", rows: [] });
    const { result } = renderHook(() => useArea("coding"), { wrapper });
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/areas/coding");
  });

  it("removing a trial row retires the trial", async () => {
    const { wrapper } = setup();
    const { result } = renderHook(() => useRemoveAreaRow(), { wrapper });
    result.current.mutate(row({ id: 7, trial: true }));
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/knowledge/7/retire-trial", { method: "POST" });
    expect(daemon.apiFetch.mock.calls.some(([p]) => String(p).includes("/revert"))).toBe(false);
  });

  it("removing a permanent row reverts it with the owner note", async () => {
    const { wrapper } = setup();
    const { result } = renderHook(() => useRemoveAreaRow(), { wrapper });
    result.current.mutate(row({ id: 8, trial: false }));
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/knowledge/8/revert", {
      method: "POST",
      body: JSON.stringify({ note: "removed by the owner" }),
    });
  });

  it("keeping posts confirm-trial", async () => {
    const { wrapper } = setup();
    const { result } = renderHook(() => useKeepAreaRow(), { wrapper });
    result.current.mutate(7);
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/knowledge/7/confirm-trial", { method: "POST" });
  });

  it("setting an agent's area PUTs {area} and null clears it", async () => {
    const { wrapper } = setup();
    const { result } = renderHook(() => useSetAgentArea(), { wrapper });
    result.current.mutate({ agentId: "a/b", area: null });
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/agents/a%2Fb/area", {
      method: "PUT",
      body: '{"area":null}',
    });
  });

  it("gainLabel", () => {
    expect(gainLabel(null)).toBe("-");
    expect(gainLabel({ rounds: 0, gain: null })).toBe("No gain yet");
    expect(gainLabel({ rounds: 2, gain: 0.35 })).toBe("+0.35");
    expect(gainLabel({ rounds: 1, gain: -0.1 })).toBe("-0.10");
  });

  it("a mutation invalidates the areas and knowledge caches", async () => {
    const { client, wrapper } = setup();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    const { result } = renderHook(() => useKeepAreaRow(), { wrapper });
    result.current.mutate(7);
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    const called = invalidate.mock.calls.map(([f]) => f?.queryKey);
    expect(called).toContainEqual(keys.areas.all);
    expect(called).toContainEqual(keys.knowledge.all);
  });
});
