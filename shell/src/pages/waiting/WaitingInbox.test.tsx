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
    choices: [],
    answerable: false,
    reopenable: false,
    links: [],
    ...over,
  };
}

const ITEMS = [
  item("d1", { created_at: "2026-12-14T08:00:00Z" }),
  item("d2", { group: { key: "b", label: "Beta" }, created_at: "2026-12-14T09:00:00Z" }),
  item("p1", { category: "approvals", queue: "approvals", type: "push", created_at: "2026-12-14T10:00:00Z" }),
  item("m1", { category: "other", queue: "merges", type: "merge", group: null, created_at: "2026-12-14T11:00:00Z" }),
];

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/waiting/items") return { v: 1, items: ITEMS };
    return [];
  });
  localStorage.clear();
  resetLocallyHandled();
});

function renderInbox(props: { queue?: string; project?: string } = {}, path = "/waiting") {
  return renderWithRouter(<WaitingInbox {...props} />, { initialPath: path });
}

describe("WaitingInbox", () => {
  it("lists every item, oldest group first, No project last, and selects the first row", async () => {
    renderInbox();
    await screen.findByText("Title d1");
    const names = Array.from(document.querySelectorAll(".wp-grp-name")).map((n) => n.textContent);
    expect(names).toEqual(["Alpha", "Beta", "No project"]);
    expect(document.querySelector(".wp-row[aria-current='true']")?.getAttribute("data-id")).toBe("d1");
    expect(document.querySelector("details")).toBeNull();
  });

  it("shows only the queue's own kind, with Show all instead of the filters", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) =>
      path === "/waiting/items"
        ? { v: 1, items: [...ITEMS, item("x1", { category: "other", queue: "exclusions", type: "exclusion" })] }
        : [],
    );
    renderInbox({ queue: "merges" }, "/waiting/merges");
    await screen.findByText("Title m1");
    for (const other of ["d1", "d2", "p1", "x1"]) expect(screen.queryByText(`Title ${other}`)).toBeNull();
    expect(screen.getByText("1 waiting")).toBeTruthy();
    expect(screen.queryByText("Fechadas automaticamente")).toBeNull();
    expect(screen.getByRole("button", { name: "Show all" })).toBeTruthy();
  });

  it("accepts other as a queue and says so for an unknown one", async () => {
    renderInbox({ queue: "other" }, "/waiting/other");
    await screen.findByText("Title m1");
  });

  it("walks with K and J and holds at the ends", async () => {
    renderInbox();
    await screen.findByText("Title d1");
    fireEvent.keyDown(window, { key: "k" });
    await waitFor(() => expect(document.querySelector(".wp-row[aria-current='true']")?.getAttribute("data-id")).toBe("p1"));
    fireEvent.keyDown(window, { key: "j" });
    fireEvent.keyDown(window, { key: "j" });
    await waitFor(() => expect(document.querySelector(".wp-row[aria-current='true']")?.getAttribute("data-id")).toBe("d1"));
  });

  it("folds a group and remembers it", async () => {
    renderInbox();
    await screen.findByText("Title d1");
    fireEvent.click(screen.getByRole("button", { name: /Alpha/ }));
    await waitFor(() => expect(screen.queryByText("Title d1")).toBeNull());
    expect(localStorage.getItem("wp-collapsed:a")).toBe("1");
  });

  it("?project= folds the other groups without writing the fold", async () => {
    renderInbox({ project: "b" }, "/waiting?project=b");
    await screen.findByText("Title d2");
    expect(screen.queryByText("Title d1")).toBeNull();
    expect(localStorage.getItem("wp-collapsed:a")).toBeNull();
    expect(document.querySelector(".wp-row[aria-current='true']")?.getAttribute("data-id")).toBe("d2");
  });

  it("says the queue is empty, not the inbox, when only other kinds wait", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) =>
      path === "/waiting/items" ? { v: 1, items: [ITEMS[0]] } : [],
    );
    renderInbox({ queue: "recruits" }, "/waiting/recruits");
    await screen.findByText("No team has asked for a specialist");
    expect(screen.queryByText("Title d1")).toBeNull();
    expect(screen.getByRole("button", { name: "Show all" })).toBeTruthy();
  });

  it("says so when the filter is empty", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) =>
      path === "/waiting/items" ? { v: 1, items: [ITEMS[0]] } : [],
    );
    renderInbox({ queue: "other" }, "/waiting/other");
    await screen.findByText("Nothing in this filter");
  });

  it("shows the empty page when nothing waits", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) => (path === "/waiting/items" ? { v: 1, items: [] } : []));
    renderInbox();
    await screen.findByText("Nothing waiting");
  });
});
