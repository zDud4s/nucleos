import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import type { WaitingItem } from "../../data/waiting-items";
import { resetLocallyHandled } from "../../data/waiting-actions";
import { renderWithRouter } from "../../test/harness";
import { WaitingInbox } from "./WaitingInbox";

function item(id: string, over: Partial<WaitingItem> = {}): WaitingItem {
  return {
    id,
    type: "question",
    type_label: "Question",
    category: "decisions",
    queue: "decisions",
    group: { key: "a", label: "Alpha" },
    project: "a",
    source: "s",
    created_at: "2026-12-14T10:00:00Z",
    title: `Title ${id}`,
    summary: "sum",
    question: `Question ${id}?`,
    cause: "",
    evidence: [],
    choices: [{ id: "yes", label: "Approve", past: "Approved", consequence: "Goes ahead", tone: "affirm" }],
    answerable: false,
    reopenable: false,
    links: [],
    ...over,
  };
}

/** Walked in this order: Alpha (d1, d2), then Beta (b1). */
const ITEMS = [
  item("d1", { created_at: "2026-12-14T08:00:00Z" }),
  item("d2", { created_at: "2026-12-14T09:00:00Z" }),
  item("b1", { group: { key: "b", label: "Beta" }, created_at: "2026-12-14T10:00:00Z" }),
];

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  // A posted choice stays gone, as it would on the daemon: the refetch must not bring it back.
  const posted = new Set<string>();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/waiting/items") return { v: 1, items: ITEMS.filter((i) => !posted.has(i.id)) };
    const chosen = /^\/waiting\/items\/([^/]+)\/choose$/.exec(path);
    if (chosen) posted.add(chosen[1]);
    return [];
  });
  localStorage.clear();
  resetLocallyHandled();
});

async function startReview() {
  renderWithRouter(<WaitingInbox />, { initialPath: "/waiting" });
  await screen.findByRole("button", { name: /Review all/ });
  await waitFor(() => expect(title()).toBe("Question d1?"));
  press("v");
  await screen.findByRole("heading", { level: 1, name: "Waiting, review" });
}

const press = (key: string) => fireEvent.keyDown(window, { key });
const title = () => document.querySelector(".wp-title")?.textContent;
const onScreen = (id: string) => waitFor(() => expect(title()).toBe(`Question ${id}?`));
const handled = () => screen.getByRole("progressbar", { name: "Handled" }).getAttribute("aria-valuenow");

describe("Waiting review", () => {
  it("walks forward with K and back with J, holding at the first item", async () => {
    await startReview();
    expect(document.querySelector(".wp-list")).toBeNull();
    press("k");
    await onScreen("d2");
    press("j");
    press("j");
    await onScreen("d1");
  });

  it("walks folded groups too", async () => {
    renderWithRouter(<WaitingInbox />, { initialPath: "/waiting" });
    fireEvent.click(await screen.findByRole("button", { name: /Alpha/ }));
    await onScreen("b1");
    press("v");
    await onScreen("d1");
  });

  it("Esc returns to the item that was on screen", async () => {
    await startReview();
    press("k");
    await onScreen("d2");
    press("Escape");
    await waitFor(() =>
      expect(document.querySelector(".wp-row[aria-current='true']")?.getAttribute("data-id")).toBe("d2"),
    );
  });

  it("counts a handled item, then offers the skipped ones again", async () => {
    await startReview();
    press("a");
    await onScreen("d2");
    expect(handled()).toBe("1");
    press("s");
    press("s");
    await screen.findByRole("heading", { name: "Review done" });
    expect(document.querySelector(".wp-summary")?.textContent).toBe("1 approved2 skipped");
    fireEvent.click(screen.getByRole("button", { name: "Review skipped" }));
    await onScreen("d2");
    expect(handled()).toBe("0");
  });

  it("says All clear once every item is handled", async () => {
    await startReview();
    press("a");
    await onScreen("d2");
    press("a");
    await onScreen("b1");
    press("a");
    await screen.findByRole("heading", { name: "All clear" });
  });
});
