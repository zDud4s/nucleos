import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { renderWithRouter } from "../test/harness";
import { BriefingPanel } from "./BriefingPanel";
import { briefing } from "./compose.test";

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

describe("BriefingPanel", () => {
  it("shows the briefing and marks it seen with the snapshot id", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) =>
      path === "/journal/briefing" ? { snapshot_id: 7, briefing: briefing() } : { moved: true, last_visit: null },
    );
    await renderWithRouter(<BriefingPanel />, { initialPath: "/" });

    expect(await screen.findByText("Spent $1.50 · 3 runs (tree 3)")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Seen" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/journal/seen", {
        method: "POST",
        body: JSON.stringify({ snapshot_id: 7 }),
      }),
    );
    await waitFor(() => expect(screen.queryByText("Since your last visit")).toBeNull());
  });

  it("reopens a past snapshot", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) => {
      if (path === "/journal/briefing") return { snapshot_id: 7, briefing: briefing() };
      return { snapshot_id: 6, created_at: "2026-11-28T00:00:00Z", briefing: briefing({ spend: { usd: 9, runs: 1, unmeasured_runs: 0, by_origin: [] } }) };
    });
    await renderWithRouter(<BriefingPanel />, { initialPath: "/" });

    fireEvent.click(await screen.findByRole("button", { name: "Previous briefing" }));
    expect(await screen.findByText("Spent $9.00 · 1 run")).toBeTruthy();
    expect(daemon.apiFetch).toHaveBeenCalledWith("/journal/briefing/6");
  });

  it("renders nothing when the daemon has no briefing", async () => {
    daemon.apiFetch.mockRejectedValue(new Error("down"));
    const { container } = await renderWithRouter(<BriefingPanel />, { initialPath: "/" });
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalled());
    expect(screen.queryByText("Since your last visit")).toBeNull();
    expect(container.querySelector("[role=dialog]")).toBeNull();
  });
});
