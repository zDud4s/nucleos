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
const INHERITED = { ...ROW, id: "sq-2", question: "Left open?", answer: "not_a_question", closed_by: "rule:inherited_point", citation: null };
const HAND = { ...ROW, id: "sq-3", question: "By hand?", closed_by: "owner" };
let reopened = false;

beforeEach(() => {
  reopened = false;
  daemon.apiFetch.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  daemon.apiFetch.mockImplementation(async (path: string, init?: { method?: string }) => {
    if (path === "/waiting/items") return { v: 1, items: [] };
    if (init?.method === "POST" && path === "/decisions/sq-1/reopen") {
      reopened = true;
      return undefined;
    }
    if (path === "/decisions?closed_by=rule:answered_in_spec") return reopened ? [] : [ROW, HAND];
    if (path === "/decisions?closed_by=rule:inherited_point") return [INHERITED];
    return [];
  });
});

describe("Fechadas automaticamente", () => {
  it("lists rule-closed items only, with the citation behind a Disclosure", async () => {
    renderWithRouter(<WaitingInbox />, { initialPath: "/waiting" });
    fireEvent.click(await screen.findByText("Fechadas automaticamente"));
    await screen.findByText("Which store?");
    expect(screen.getByText("Left open?")).toBeTruthy();
    expect(screen.queryByText("By hand?")).toBeNull();
    expect(screen.getByText("SQLite")).toBeTruthy();
    const toggle = screen.getByRole("button", { name: "Citação" });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText("SQLite is the store")).toBeTruthy();
    expect(screen.getByText("§3")).toBeTruthy();
  });

  it("Reabrir reopens through the daemon and the item leaves the filter", async () => {
    renderWithRouter(<WaitingInbox />, { initialPath: "/waiting" });
    fireEvent.click(await screen.findByText("Fechadas automaticamente"));
    await screen.findByText("Which store?");
    fireEvent.click(screen.getAllByRole("button", { name: "Reabrir" })[0]);
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/decisions/sq-1/reopen", expect.objectContaining({ method: "POST" })),
    );
    await waitFor(() => expect(screen.queryByText("Which store?")).toBeNull());
  });
});
