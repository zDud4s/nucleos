import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { Outlet, RouterProvider, createMemoryHistory, createRootRoute, createRoute, createRouter } from "@tanstack/react-router";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import { createAppQueryClient } from "../../app/queryClient";
import { proposal } from "../../test/harness";
import { RecruitEdit } from "./RecruitEdit";

const input = JSON.stringify({ name: "Night operator", speciality: "ops", prompt: "Watch.", engine: "claude", model: null, area: "ops" });

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/proposals/recruits") return [proposal({ id: 5, tool_input: input })];
    if (path === "/proposals/5/approve") return { agent_id: "night-operator" };
    return [];
  });
});

async function mount() {
  const root = createRootRoute({ component: Outlet });
  const edit = createRoute({ getParentRoute: () => root, path: "/waiting/recruit/$id", component: RecruitEdit });
  const inbox = createRoute({ getParentRoute: () => root, path: "/waiting", component: () => <p>inbox</p> });
  const router = createRouter({
    routeTree: root.addChildren([edit, inbox]),
    history: createMemoryHistory({ initialEntries: ["/waiting/recruit/5"] }),
    defaultPreload: false,
  });
  await router.load();
  render(
    <QueryClientProvider client={createAppQueryClient()}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  return router;
}

describe("RecruitEdit", () => {
  it("hires with the edited values and returns to /waiting", async () => {
    const router = await mount();
    const name = (await screen.findByDisplayValue("Night operator")) as HTMLInputElement;
    fireEvent.change(name, { target: { value: "Day operator" } });
    fireEvent.click(screen.getByRole("button", { name: "Hire" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/waiting"));
    const call = daemon.apiFetch.mock.calls.find((c) => c[0] === "/proposals/5/approve");
    expect(JSON.parse(call![1].body).hire.name).toBe("Day operator");
  });
});
