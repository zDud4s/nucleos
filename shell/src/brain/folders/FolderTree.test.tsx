import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { ApiRefusal } from "../../data/client";
import type { FolderEvent, FolderNode, FolderSuggestion, FolderTree as Tree } from "../../data/brain-folders";
import { renderWithQuery } from "../../test/harness";
import { FolderTree } from "./FolderTree";
import { ProposedFolder } from "./ProposedFolder";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

function folder(overrides: Partial<FolderNode> & Pick<FolderNode, "id" | "name">): FolderNode {
  return {
    parent_id: 1,
    kind: "user",
    path: overrides.name,
    visibility: "inherit",
    agent_visible: true,
    has_text: false,
    items: 0,
    folders: 0,
    ...overrides,
  };
}

const TREE: Tree = {
  folders: [
    folder({ id: 1, name: "", parent_id: null, kind: "root", path: "" }),
    folder({ id: 2, name: "Inbox", kind: "inbox", items: 1 }),
    folder({ id: 3, name: "Work", items: 2 }),
    folder({ id: 4, name: "Home", items: 0, agent_visible: false, visibility: "off" }),
  ],
  items: [
    { id: 10, kind: "note", title: "Ship notes", folder_id: 3, status: "active" },
    { id: 11, kind: "lesson", title: "Prefer small diffs", folder_id: 3, status: "active" },
    { id: 12, kind: "note", title: "Loose thought", folder_id: 2, status: "active" },
    { id: 13, kind: "lesson", title: "Lesson to approve", folder_id: 2, status: "proposed" },
  ],
  unfiled: 2,
  inbox_id: 2,
};

const SUGGESTIONS: FolderSuggestion[] = [
  { item_kind: "note", item_id: 12, folder_id: 3, theme_id: null, score: 0.9, created_at: "2026-12-06T10:00:00Z" },
  { item_kind: "lesson", item_id: 13, folder_id: 4, theme_id: null, score: 0.8, created_at: "2026-12-06T10:00:00Z" },
];

const EVENTS: FolderEvent[] = [
  { id: 1, event: "moved", who: "agent:brain", at: "2026-12-06T09:00:00Z", item_kind: "note", item_id: 10, detail: null },
  { id: 2, event: "renamed", who: "owner", at: "2026-12-06T09:30:00Z", item_kind: null, item_id: null, detail: null },
];

function serve(overrides: Record<string, unknown> = {}) {
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path in overrides) {
      const value = overrides[path];
      if (value instanceof Error) throw value;
      return value;
    }
    if (path === "/brain/folders") return TREE;
    if (path === "/brain/folders/suggestions") return SUGGESTIONS;
    if (path.startsWith("/brain/folders/3/events")) return EVENTS;
    return undefined;
  });
}

function calls(method: string, path: string) {
  return daemon.apiFetch.mock.calls.filter(
    ([p, init]) => p === path && (init as RequestInit | undefined)?.method === method,
  );
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
  serve();
});

describe("FolderTree", () => {
  it("draws the Inbox on top with the unfiled count, then the folders with their counts and items", async () => {
    renderWithQuery(<FolderTree />);

    const inbox = await screen.findByRole("region", { name: "Inbox" });
    expect(within(inbox).getByRole("button", { name: /Inbox\s*2/ })).toBeTruthy();
    expect(within(inbox).getByRole("button", { name: "Loose thought" })).toBeTruthy();
    // A lesson waiting for approval still counts and shows.
    expect(within(inbox).getByRole("button", { name: "Lesson to approve" })).toBeTruthy();

    const folders = screen.getByRole("list", { name: "Folders" });
    expect(inbox.compareDocumentPosition(folders) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(within(folders).getByRole("button", { name: "Work, 2 items" })).toBeTruthy();
    expect(within(folders).getByRole("button", { name: "Home, 0 items" })).toBeTruthy();

    const work = within(folders).getByRole("listitem", { name: "Work" });
    expect(within(work).getByRole("button", { name: "Ship notes" })).toBeTruthy();
    expect(within(work).getByRole("button", { name: "Prefer small diffs" })).toBeTruthy();
  });

  it("collapses a folder to hide its items", async () => {
    renderWithQuery(<FolderTree />);
    fireEvent.click(await screen.findByRole("button", { name: "Work, 2 items" }));
    expect(screen.queryByRole("button", { name: "Ship notes" })).toBeNull();
  });

  it("opens an item through onItem", async () => {
    const onItem = vi.fn();
    renderWithQuery(<FolderTree onItem={onItem} />);
    fireEvent.click(await screen.findByRole("button", { name: "Ship notes" }));
    fireEvent.click(screen.getByRole("button", { name: "Prefer small diffs" }));
    expect(onItem).toHaveBeenNthCalledWith(1, "note:10");
    expect(onItem).toHaveBeenNthCalledWith(2, "knowledge:11");
  });

  it("moves a note by the menu", async () => {
    renderWithQuery(<FolderTree />);
    const row = (await screen.findByRole("button", { name: "Ship notes" })).closest("li") as HTMLElement;
    fireEvent.click(within(row).getByRole("button", { name: "Move to..." }));
    fireEvent.change(within(row).getByRole("combobox", { name: "Move Ship notes to" }), {
      target: { value: "4" },
    });

    await waitFor(() => expect(calls("PATCH", "/owner-notes/10/folder")).toHaveLength(1));
    expect(JSON.parse((calls("PATCH", "/owner-notes/10/folder")[0][1] as RequestInit).body as string)).toEqual({
      folder_id: 4,
    });
  });

  it("moves a lesson through the knowledge route", async () => {
    renderWithQuery(<FolderTree />);
    const row = (await screen.findByRole("button", { name: "Prefer small diffs" })).closest("li") as HTMLElement;
    fireEvent.click(within(row).getByRole("button", { name: "Move to..." }));
    fireEvent.change(within(row).getByRole("combobox", { name: "Move Prefer small diffs to" }), {
      target: { value: "4" },
    });
    await waitFor(() => expect(calls("PATCH", "/knowledge/11/folder")).toHaveLength(1));
  });

  it("accepts a suggestion in one click", async () => {
    renderWithQuery(<FolderTree />);
    expect(await screen.findByText("→ Work")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Move Loose thought to Work" }));
    await waitFor(() => expect(calls("POST", "/brain/folders/suggestions/note/12/accept")).toHaveLength(1));
  });

  it("dismisses a suggestion from the More disclosure", async () => {
    renderWithQuery(<FolderTree />);
    await screen.findByText("→ Work");
    const row = screen.getByRole("button", { name: "Loose thought" }).closest("li") as HTMLElement;
    fireEvent.click(within(row).getByRole("button", { name: "More" }));
    fireEvent.click(within(row).getByRole("button", { name: "Dismiss suggestion for Loose thought" }));
    await waitFor(() => expect(calls("DELETE", "/brain/folders/suggestions/note/12")).toHaveLength(1));
  });

  it("still draws the tree when the suggestion routes are not there", async () => {
    serve({ "/brain/folders/suggestions": new ApiRefusal(404, "not_found", "no such route") });
    renderWithQuery(<FolderTree />);
    expect(await screen.findByRole("button", { name: "Loose thought" })).toBeTruthy();
    expect(screen.queryByText(/^→/)).toBeNull();
  });

  it("toggles what agents can see", async () => {
    renderWithQuery(<FolderTree />);
    const work = await screen.findByRole("button", { name: "Agents can see Work" });
    expect(work.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("button", { name: "Agents can see Home" }).getAttribute("aria-pressed")).toBe("false");

    fireEvent.click(work);
    await waitFor(() => expect(calls("PUT", "/brain/folders/3/agent-visible")).toHaveLength(1));
    expect(JSON.parse((calls("PUT", "/brain/folders/3/agent-visible")[0][1] as RequestInit).body as string)).toEqual({
      visibility: "off",
    });
  });

  it("creates a folder at the top", async () => {
    renderWithQuery(<FolderTree />);
    fireEvent.click(await screen.findByRole("button", { name: "New folder" }));
    fireEvent.change(screen.getByRole("textbox", { name: "New folder name" }), { target: { value: "  Reading " } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(calls("POST", "/brain/folders")).toHaveLength(1));
    expect(JSON.parse((calls("POST", "/brain/folders")[0][1] as RequestInit).body as string)).toEqual({
      name: "Reading",
      parent_id: 1,
    });
  });

  it("renames a folder from its actions", async () => {
    renderWithQuery(<FolderTree />);
    const work = (await screen.findByRole("listitem", { name: "Work" })) as HTMLElement;
    fireEvent.click(within(work).getAllByRole("button", { name: "Actions" })[0]);
    fireEvent.click(within(work).getAllByRole("button", { name: "Rename" })[0]);
    const box = within(work).getByRole("textbox", { name: "New name" });
    expect((box as HTMLInputElement).value).toBe("Work");
    fireEvent.change(box, { target: { value: "Job" } });
    fireEvent.click(within(work).getByRole("button", { name: "Save" }));

    await waitFor(() => expect(calls("PATCH", "/brain/folders/3")).toHaveLength(1));
    expect(JSON.parse((calls("PATCH", "/brain/folders/3")[0][1] as RequestInit).body as string)).toEqual({
      name: "Job",
    });
  });

  it("offers Move contents to... when a delete is refused as not empty", async () => {
    serve({ "/brain/folders/3": new ApiRefusal(409, "not_empty", "folder has items") });
    renderWithQuery(<FolderTree />);
    const work = (await screen.findByRole("listitem", { name: "Work" })) as HTMLElement;
    fireEvent.click(within(work).getAllByRole("button", { name: "Actions" })[0]);
    fireEvent.click(within(work).getAllByRole("button", { name: "Delete" })[0]);

    const group = await within(work).findByRole("group", { name: "Delete Work" });
    fireEvent.click(within(group).getByRole("button", { name: "Move contents to..." }));
    fireEvent.change(within(group).getByRole("combobox", { name: "Move contents of Work to" }), {
      target: { value: "4" },
    });

    await waitFor(() => expect(calls("POST", "/brain/folders/3/move-contents")).toHaveLength(1));
    expect(
      JSON.parse((calls("POST", "/brain/folders/3/move-contents")[0][1] as RequestInit).body as string),
    ).toEqual({ to: 4 });
  });

  it("lists what agents touched in a folder once the disclosure opens, without the owner's own edits", async () => {
    renderWithQuery(<FolderTree />);
    const work = (await screen.findByRole("listitem", { name: "Work" })) as HTMLElement;
    expect(calls("GET", "/brain/folders/3/events?limit=20")).toHaveLength(0);
    expect(daemon.apiFetch.mock.calls.some(([p]) => String(p).includes("/events"))).toBe(false);

    fireEvent.click(within(work).getByRole("button", { name: "What agents touched in Work" }));
    await waitFor(() =>
      expect(daemon.apiFetch.mock.calls.some(([p]) => p === "/brain/folders/3/events?limit=20")).toBe(true),
    );
    expect(await within(work).findByText(/agent:brain/)).toBeTruthy();
    expect(within(work).queryByText(/renamed/)).toBeNull();
  });

  it("says so when the tree cannot be read", async () => {
    serve({ "/brain/folders": new ApiRefusal(500, "internal", "boom") });
    renderWithQuery(<FolderTree />);
    expect(await screen.findByText("Folders could not be read")).toBeTruthy();
  });
});

describe("ProposedFolder", () => {
  it("shows the proposed folder for a lesson and lets the owner change it", async () => {
    renderWithQuery(<ProposedFolder lessonId={13} title="Lesson to approve" />);
    expect(await screen.findByText("→ Home")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Change folder" }));
    fireEvent.change(screen.getByRole("combobox", { name: "Change folder of Lesson to approve to" }), {
      target: { value: "3" },
    });

    await waitFor(() => expect(calls("PATCH", "/knowledge/13/folder")).toHaveLength(1));
    expect(JSON.parse((calls("PATCH", "/knowledge/13/folder")[0][1] as RequestInit).body as string)).toEqual({
      folder_id: 3,
    });
  });

  it("draws nothing for a lesson with no suggestion", async () => {
    const { container } = renderWithQuery(<ProposedFolder lessonId={99} title="Other" />);
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/brain/folders/suggestions"));
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/brain/folders"));
    expect(container.textContent).not.toContain("→");
  });
});
