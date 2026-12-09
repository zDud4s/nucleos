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
import { useCloneDefault, useTakeProject } from "./holder";

function wrap() {
  const client = createAppQueryClient();
  const wrapper = ({ children }: { children: ReactNode }) => createElement(QueryClientProvider, { client }, children);
  return { client, wrapper };
}

describe("useTakeProject", () => {
  it("posts_to_the_target_machine_and_invalidates_the_registry_and_runs", async () => {
    daemon.apiFetch.mockResolvedValue({ epoch: 2, pulled: 0, conflicts: 0, cloned: false });
    const { client, wrapper } = wrap();
    const spy = vi.spyOn(client, "invalidateQueries");
    const { result } = renderHook(() => useTakeProject(), { wrapper });
    result.current.mutate({ uid: "u1", machine: "tower" });
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenCalledWith(
      "/central/projects/u1/take",
      { method: "POST", body: "{}" },
      "tower",
    );
    expect(spy).toHaveBeenCalledWith({ queryKey: ["central", "projects"] });
    expect(spy).toHaveBeenCalledWith({ queryKey: ["runs"] });
  });

  it("sends_clone_parent_dir_only_when_set", async () => {
    daemon.apiFetch.mockResolvedValue({});
    const { wrapper } = wrap();
    const { result } = renderHook(() => useTakeProject(), { wrapper });
    result.current.mutate({ uid: "u1", machine: "here", parentDir: "D:/work" });
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(daemon.apiFetch).toHaveBeenLastCalledWith("/central/projects/u1/take", {
      method: "POST",
      body: JSON.stringify({ clone: { parent_dir: "D:/work" } }),
    });
  });
});

describe("useCloneDefault", () => {
  it("reads_the_default_from_the_taking_machine", async () => {
    daemon.apiFetch.mockResolvedValue({ parent_dir: "C:/home/NucleOS/Projects" });
    const { wrapper } = wrap();
    const { result } = renderHook(() => useCloneDefault("tower"), { wrapper });
    await waitFor(() => expect(result.current.data?.parent_dir).toBe("C:/home/NucleOS/Projects"));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/central/clone-default", undefined, "tower");
  });
});
