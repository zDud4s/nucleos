import { describe, expect, it, vi } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { createElement, type ReactNode } from "react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("./client", async (original) => ({
  ...(await original<typeof import("./client")>()),
  ...daemon,
}));

import { createAppQueryClient } from "../app/queryClient";
import { useCentralProjects } from "./central";

describe("useCentralProjects", () => {
  it("reads_the_central_projects_route", async () => {
    daemon.apiFetch.mockResolvedValue({ projects: [], synced_at: null, pending: 0, outdated: false });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(QueryClientProvider, { client }, children);
    const { result } = renderHook(() => useCentralProjects(), { wrapper });
    await waitFor(() => expect(result.current.data?.pending).toBe(0));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/central/projects");
  });

  it("a_central_project_carries_its_holder", async () => {
    daemon.apiFetch.mockResolvedValue({
      projects: [
        {
          project_uid: "u1",
          slug: "alpha",
          remote: null,
          machines: [],
          holder: { machine_id: "m1", epoch: 4 },
        },
      ],
      synced_at: null,
      pending: 0,
      outdated: false,
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(QueryClientProvider, { client }, children);
    const { result } = renderHook(() => useCentralProjects(), { wrapper });
    await waitFor(() => expect(result.current.data?.projects[0].holder).toEqual({ machine_id: "m1", epoch: 4 }));
  });
});
