import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import { renderWithRouter } from "../../test/harness";
import { WaitingInbox } from "./WaitingInbox";

const ROW = {
  id: "sq-1",
  question: "Which store?\nlong detail",
  answer: "SQLite",
  status: "closed",
  closed_by: "rule:answered_in_spec",
  closed_at: "2026-12-17T10:00:00Z",
  citation: JSON.stringify({ spec_path: "s.md", section: "§3", quote: "SQLite is the store" }),
};

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/waiting/items") return { v: 1, items: [] };
    if (path === "/decisions?closed_by=rule:answered_in_spec") return [ROW];
    return [];
  });
});

describe("Fechadas automaticamente", () => {
  it("lists title and value with Reopen, the quote on demand, and reopens through the daemon", async () => {
    renderWithRouter(<WaitingInbox />, { initialPath: "/waiting" });
    fireEvent.click(await screen.findByText("Fechadas automaticamente"));
    await screen.findByText("Which store?");
    expect(screen.getByText("SQLite")).toBeTruthy();
    expect(screen.queryByText("SQLite is the store")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Reopen" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/decisions/sq-1/reopen", expect.objectContaining({ method: "POST" })),
    );
  });
});
