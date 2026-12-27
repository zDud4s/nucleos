import { PHONE_QUERY } from "../lib/useIsPhone";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { Brain, validateBrainSearch } from "./Brain";
import type { NoteLink, NotesGraph, OwnerNote, WeeklyReview } from "../data/owner-notes";
import type { GModel } from "../brain/graph-types";
import { known } from "../brain/knowledge/test-helpers";
import { renderWithRouter } from "../test/harness";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

// The canvas is its own suite's business: here it is a list of the node ids it was handed, and
// each one a button that selects it.
vi.mock("../brain/ForceGraph", () => ({
  ForceGraph: ({ model, onSelect, compact }: { model: GModel; onSelect: (id: string) => void; compact?: boolean }) => (
    <ul aria-label={compact ? "Local graph nodes" : "Graph nodes"}>
      {model.nodes.map((node) => (
        <li key={node.id}>
          <button type="button" onClick={() => onSelect(node.id)}>
            {node.id}
          </button>
        </li>
      ))}
    </ul>
  ),
}));

beforeEach(() => {
  window.sessionStorage.clear();
  window.localStorage.clear();
  daemon.apiFetch.mockReset();
});

function note(over: Partial<OwnerNote> = {}): OwnerNote {
  return {
    id: 1,
    text: "Rust owns the state",
    origin: "shell",
    state: "active",
    created_at: "2026-09-01T09:00:00+00:00",
    updated_at: "2026-09-01T09:00:00+00:00",
    ...over,
  };
}

function link(over: Partial<NoteLink> = {}): NoteLink {
  return {
    id: 1,
    note_id: 1,
    link_type: "relates",
    target_kind: "project",
    target_ref: "nucleos",
    created_at: "2026-09-01T09:00:00+00:00",
    ...over,
  };
}

const GRAPH: NotesGraph = {
  notes: [note(), note({ id: 2, text: "Second thought" })],
  links: [link(), link({ id: 2, note_id: 2, target_kind: "note", target_ref: "1" })],
  targets: [{ kind: "project", ref: "nucleos", label: "nucleos", missing: false }],
};

const REVIEW: WeeklyReview = {
  week_start: "2026-10-19T00:00:00+00:00",
  week_end: "2026-10-26T00:00:00+00:00",
  created: [note(), note({ id: 2, text: "Second thought" })],
  unlinked: [note({ id: 2, text: "Second thought" })],
  unlinked_total: 3,
  resurfaced: [note({ id: 5, text: "Old idea worth a second look" })],
  waiting_proposals: 1,
};

const AREA_LIST = [
  { slug: "coding", display_name: "Coding", permanent: 0, trial: 0, agents: 1, study_in_flight: false, last_study_at: null },
  { slug: "review", display_name: "Review", permanent: 0, trial: 0, agents: 1, study_in_flight: false, last_study_at: null },
];

const FOLDER_TREE = {
  folders: [
    { id: 1, parent_id: null, name: "", kind: "root", path: "", visibility: "inherit", agent_visible: true, has_text: false, items: 0, folders: 2 },
    { id: 2, parent_id: 1, name: "Inbox", kind: "inbox", path: "Inbox", visibility: "inherit", agent_visible: true, has_text: false, items: 0, folders: 0 },
    { id: 3, parent_id: 1, name: "Work", kind: "user", path: "Work", visibility: "inherit", agent_visible: true, has_text: false, items: 0, folders: 0 },
  ],
  items: [],
  unfiled: 0,
  inbox_id: 2,
};

interface Served {
  listed?: OwnerNote[];
  matched?: OwnerNote[];
  graph?: NotesGraph;
  review?: WeeklyReview;
  /** Absent answers `[]`; an Error rejects. */
  knowledge?: Error;
}

function daemonWith({ listed = [], matched = [], graph = GRAPH, review = REVIEW, knowledge }: Served = {}) {
  return (path: string, init?: RequestInit) => {
    if (path.startsWith("/owner-notes/search")) return Promise.resolve(matched);
    if (path.startsWith("/owner-notes/graph")) return Promise.resolve(graph);
    if (path === "/owner-notes/review") return Promise.resolve(review);
    if (/^\/owner-notes\/\d+\/related/.test(path) || path.startsWith("/owner-notes/by-target?")) return Promise.resolve([]);
    if (path.startsWith("/owner-notes?")) return Promise.resolve(listed);
    if (path === "/owner-notes" && init?.method === "POST") return Promise.resolve({ id: 9 });
    const detail = /^\/owner-notes\/(\d+)$/.exec(path);
    if (detail && init === undefined) {
      const found = graph.notes.find((n) => n.id === Number(detail[1]));
      if (found) return Promise.resolve({ note: found, links_out: [], links_in: [], events: [] });
    }
    if (path === "/knowledge") return knowledge ? Promise.reject(knowledge) : Promise.resolve([]);
    if (path === "/projects") return Promise.resolve([]);
    if (path === "/brain/folders") return Promise.resolve(FOLDER_TREE);
    if (path === "/brain/folders/suggestions") return Promise.resolve([]);
    if (path === "/areas") return Promise.resolve([AREA_LIST[0], AREA_LIST[1]]);
    const area = /^\/areas\/([a-z-]+)$/.exec(path);
    if (area) {
      const found = AREA_LIST.find((a) => a.slug === area[1]);
      if (found) {
        return Promise.resolve({
          slug: found.slug,
          display_name: found.display_name,
          study_in_flight: false,
          last_study_at: null,
          rows: [],
        });
      }
    }
    return Promise.reject(new Error(`unexpected ${path}`));
  };
}

describe("Brain", () => {
  it("saving the capture box creates a note from the shell", async () => {
    daemon.apiFetch.mockImplementation(daemonWith({ listed: [note()] }));
    await renderWithRouter(<Brain />, { initialPath: "/brain" });

    const box = await screen.findByRole("textbox", { name: "Capture a note" });
    fireEvent.change(box, { target: { value: "  a new thought " } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/owner-notes",
        expect.objectContaining({
          method: "POST",
          body: JSON.stringify({ text: "  a new thought ", origin: "shell" }),
        }),
      ),
    );
    await waitFor(() => expect((box as HTMLTextAreaElement).value).toBe(""));
  });

  it("the list view is the unified list, and ?item=knowledge opens the knowledge panel", async () => {
    const row = known({ id: 5, title: "Prefer small diffs", status: "active" });
    daemon.apiFetch.mockImplementation((path: string, init?: RequestInit) =>
      path === "/knowledge" ? Promise.resolve([row]) : daemonWith({ listed: [note()] })(path, init),
    );
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=list&item=knowledge:5" });

    expect(await screen.findByText("Rust owns the state")).toBeTruthy();
    expect((await screen.findAllByText(/Prefer small diffs/)).length).toBeGreaterThan(1);
  });

  it("with nothing open the aside holds the lessons to approve, and Close gives them back", async () => {
    const proposed = known({ id: 9, status: "proposed", proposal_id: 3, title: "Proposed thing" });
    daemon.apiFetch.mockImplementation((path: string, init?: RequestInit) =>
      path === "/knowledge" ? Promise.resolve([proposed]) : daemonWith({ listed: [note()] })(path, init),
    );
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=list" });

    const aside = await screen.findByRole("complementary", { name: "For you" });
    expect(await within(aside).findByRole("heading", { level: 2, name: "Lessons to approve" })).toBeTruthy();

    fireEvent.click(await screen.findByRole("button", { name: /Rust owns the state/ }));
    const open = await screen.findByRole("complementary", { name: "Selected" });
    expect(within(open).queryByRole("heading", { name: "Lessons to approve" })).toBeNull();

    fireEvent.click(within(open).getByRole("button", { name: "Close" }));
    expect(await screen.findByRole("complementary", { name: "For you" })).toBeTruthy();
  });

  it("a capture stamp focuses the capture box and keeps the view", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, {
      initialPath: "/brain?view=graph&capture=1700000000000",
    });

    const box = await screen.findByRole("textbox", { name: "Capture a note" });
    await waitFor(() => expect(document.activeElement).toBe(box));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "graph" }));
  });

  it("the view comes from the address, and switching it writes the address", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });

    const drawn = await screen.findByRole("list", { name: "Graph nodes" });
    expect(drawn.textContent).toContain("n:1");
    expect(drawn.textContent).toContain("project:nucleos");

    fireEvent.click(screen.getByRole("button", { name: "List" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "list" }));
    expect(screen.queryByRole("list", { name: "Graph nodes" })).toBeNull();
  });

  it("remembers the last view: a bare /brain opens on it, an explicit one wins", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const first = await renderWithRouter(<Brain />, { initialPath: "/brain" });
    await screen.findByRole("button", { name: "Graph" });
    fireEvent.click(screen.getByRole("button", { name: "Graph" }));
    await screen.findByRole("list", { name: "Graph nodes" });
    expect(window.localStorage.getItem("brain.view")).toBe("graph");
    first.unmount();

    const second = await renderWithRouter(<Brain />, { initialPath: "/brain" });
    expect(await screen.findByRole("list", { name: "Graph nodes" })).toBeTruthy();
    await waitFor(() => expect(second.router.state.location.search).toEqual({ view: "graph" }));
  });

  it("on a phone the Graph segment is gone and a 'Ver grafo' button opens it", async () => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query === PHONE_QUERY,
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    try {
      daemon.apiFetch.mockImplementation(daemonWith());
      const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=list" });
      await screen.findByRole("button", { name: "List" });
      expect(screen.queryByRole("button", { name: "Graph" })).toBeNull();

      fireEvent.click(screen.getByRole("button", { name: "Ver grafo" }));
      await waitFor(() => expect(router.state.location.search).toEqual({ view: "graph" }));
      expect(await screen.findByRole("list", { name: "Graph nodes" })).toBeTruthy();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("a storage that throws is ignored", async () => {
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("denied");
    });
    daemon.apiFetch.mockImplementation(daemonWith());
    await renderWithRouter(<Brain />, { initialPath: "/brain" });
    fireEvent.click(await screen.findByRole("button", { name: "Graph" }));
    expect(await screen.findByRole("list", { name: "Graph nodes" })).toBeTruthy();
    vi.restoreAllMocks();
  });

  it("switching view replaces the history entry; picking an item pushes one", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });
    await screen.findByRole("list", { name: "Graph nodes" });
    // The harness types the router as only what most tests assert on; the memory history is there.
    const entries = () => (router as unknown as { history: { length: number } }).history.length;
    const before = entries();

    fireEvent.click(screen.getByRole("button", { name: "List" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "list" }));
    expect(entries()).toBe(before);

    fireEvent.click(screen.getByRole("button", { name: "Graph" }));
    await screen.findByRole("list", { name: "Graph nodes" });
    fireEvent.click(screen.getByRole("button", { name: "n:1" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "graph", item: "note:1" }));
    expect(entries()).toBe(before + 1);
  });

  it("clicking a note in the graph puts it in the address and opens it", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });

    await screen.findByRole("list", { name: "Graph nodes" });
    fireEvent.click(screen.getByRole("button", { name: "n:1" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "graph", item: "note:1" }));
    expect(await screen.findByRole("list", { name: "Local graph nodes" })).toBeTruthy();
  });

  it("the graph view is full-bleed: no composer in the page flow, tools and legend over the canvas", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { container } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });
    await screen.findByRole("list", { name: "Graph nodes" });

    const page = container.querySelector(".brain-page");
    expect(page?.classList.contains("brain-page-graph")).toBe(true);
    // Capture lives inside the canvas stage (hidden until its tool is opened), not above it.
    expect(page?.querySelector(":scope > .brain-compose")).toBeNull();
    const stage = container.querySelector(".brain-stage");
    expect(stage?.querySelector(".brain-compose")).not.toBeNull();
    expect(screen.getByRole("list", { name: "Node colours" })).toBeTruthy();

    const capture = screen.getByRole("button", { name: "Capture" });
    expect(capture.getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(capture);
    expect(capture.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("textbox", { name: "Capture a note" })).toBeTruthy();
  });

  it("the selected node is a closable drawer over the canvas", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router, container } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });
    await screen.findByRole("list", { name: "Graph nodes" });
    expect(screen.queryByRole("complementary", { name: "Selected" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "n:1" }));
    const drawer = await screen.findByRole("complementary", { name: "Selected" });
    expect(container.querySelector(".brain-stage")?.contains(drawer)).toBe(true);

    fireEvent.click(within(drawer).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "graph" }));
    expect(screen.queryByRole("complementary", { name: "Selected" })).toBeNull();
  });

  it("an entity node opens its panel without touching the address", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });

    await screen.findByRole("list", { name: "Graph nodes" });
    fireEvent.click(screen.getByRole("button", { name: "project:nucleos" }));
    expect(await screen.findByRole("heading", { name: "project: nucleos" })).toBeTruthy();
    expect(router.state.location.search).toEqual({ view: "graph" });
  });

  it("a malformed item is ignored", async () => {
    expect(validateBrainSearch({ view: "graph", item: "knowledge:abc" })).toEqual({ view: "graph" });
    expect(validateBrainSearch({ view: "bogus", item: "note:0" })).toEqual({ view: "folders" });
    expect(validateBrainSearch({ item: "note:45" })).toEqual({ view: "folders", item: "note:45" });

    daemon.apiFetch.mockImplementation(daemonWith());
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph&item=knowledge:abc" });
    expect(await screen.findByText("Select a node")).toBeTruthy();
  });

  it("knowledge failing draws the notes anyway and says what is missing", async () => {
    daemon.apiFetch.mockImplementation(daemonWith({ knowledge: new Error("down") }));
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=graph" });

    expect(await screen.findByRole("list", { name: "Graph nodes" })).toBeTruthy();
    expect(await screen.findByText(/knowledge is not responding/i)).toBeTruthy();
    expect(screen.queryByText(/the graph is not known/)).toBeNull();
  });
  it("Escape typed in a field does not close the open item; elsewhere it does", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=list&item=note:1" });
    await screen.findByRole("complementary", { name: "Selected" });

    const box = screen.getByRole("textbox", { name: "Capture a note" });
    box.focus();
    fireEvent.keyDown(box, { key: "Escape" });
    expect(screen.getByRole("complementary", { name: "Selected" })).toBeTruthy();

    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(await screen.findByRole("complementary", { name: "For you" })).toBeTruthy();
  });

  it("a failed lessons read shows a dash and a Retry, never an empty queue", async () => {
    daemon.apiFetch.mockImplementation(daemonWith({ knowledge: new Error("down") }));
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=list" });

    const aside = await screen.findByRole("complementary", { name: "For you" });
    expect(await screen.findByRole("button", { name: "Retry" })).toBeTruthy();
    expect(within(aside).queryByText(/Nothing open/)).toBeNull();
    expect(screen.getAllByTitle(/could not be read/i)[0]!.textContent).toContain("—");
  });

  it("saving a note announces it", async () => {
    daemon.apiFetch.mockImplementation(daemonWith({ listed: [note()] }));
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=list" });
    fireEvent.change(await screen.findByRole("textbox", { name: "Capture a note" }), { target: { value: "x" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Note saved")).toBeTruthy();
  });

  it("shows the weekly review summary between the capture box and the list, and a row opens its note", async () => {
    daemon.apiFetch.mockImplementation(daemonWith({ listed: [note()] }));
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=list" });

    expect(await screen.findByText("This week: 2 written, 3 unlinked, 1 to revisit, 1 proposal waiting")).toBeTruthy();
    const capture = screen.getByRole("textbox", { name: "Capture a note" });
    const week = screen.getByRole("region", { name: "This week" });
    expect(capture.compareDocumentPosition(week) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Show" }));
    expect(screen.getByText("showing 1 of 3")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Old idea worth a second look" }));
    expect(await screen.findByRole("complementary", { name: "Selected" })).toBeTruthy();
  });

  it("Folders is the first and default tab, and the Areas tab reads Principles", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    await renderWithRouter(<Brain />, { initialPath: "/brain" });

    await screen.findByRole("button", { name: "Principles" });
    expect(screen.queryByRole("button", { name: "Areas" })).toBeNull();
    const labels = ["Folders", "List", "Graph", "Principles"].map((name) =>
      screen.getByRole("button", { name }),
    );
    expect(labels[0]!.getAttribute("aria-pressed")).toBe("true");
    for (let i = 1; i < labels.length; i += 1) {
      expect(labels[i - 1]!.compareDocumentPosition(labels[i]!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    }
  });

  it("the Principles tab is reached from the View switch and writes the address", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain" });

    fireEvent.click(await screen.findByRole("button", { name: "Principles" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ view: "areas" }));
    await waitFor(() => expect(daemon.apiFetch.mock.calls.map((call) => call[0])).toContain("/areas"));
  });

  it("?view=areas&area=review opens that area", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=areas&area=review" });

    await waitFor(() => expect(daemon.apiFetch.mock.calls.map((call) => call[0])).toContain("/areas/review"));
    expect(daemon.apiFetch.mock.calls.map((call) => call[0])).not.toContain("/areas/coding");
  });

  it("remembers the Areas view like the others", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const first = await renderWithRouter(<Brain />, { initialPath: "/brain" });
    fireEvent.click(await screen.findByRole("button", { name: "Principles" }));
    await waitFor(() => expect(window.localStorage.getItem("brain.view")).toBe("areas"));
    first.unmount();

    const second = await renderWithRouter(<Brain />, { initialPath: "/brain" });
    await waitFor(() => expect(second.router.state.location.search).toEqual({ view: "areas" }));
  });

  it("the Areas view carries no capture box", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    await renderWithRouter(<Brain />, { initialPath: "/brain?view=areas" });
    await waitFor(() => expect(daemon.apiFetch.mock.calls.map((call) => call[0])).toContain("/areas"));
    expect(screen.queryByRole("textbox", { name: /capture|note/i })).toBeNull();
  });

  it.each(["Graph", "List"])("switching from Areas to %s clears the area", async (name) => {
    daemon.apiFetch.mockImplementation(daemonWith());
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=areas&area=review" });
    await waitFor(() => expect(daemon.apiFetch.mock.calls.map((call) => call[0])).toContain("/areas/review"));

    fireEvent.click(await screen.findByRole("button", { name }));
    await waitFor(() => expect(router.state.location.search).not.toHaveProperty("area"));
    expect(router.state.location.search).toEqual(name === "Graph" ? { view: "graph" } : { view: "list" });
  });

  it("an explicit ?view=list beats a remembered Areas view", async () => {
    daemon.apiFetch.mockImplementation(daemonWith());
    window.localStorage.setItem("brain.view", "areas");
    const { router } = await renderWithRouter(<Brain />, { initialPath: "/brain?view=list" });
    await screen.findByRole("button", { name: "Principles" });
    expect(router.state.location.search).toEqual({ view: "list" });
  });

  it("area is dropped unless the view is areas", () => {
    expect(validateBrainSearch({ view: "areas", area: "review" })).toEqual({ view: "areas", area: "review" });
    expect(validateBrainSearch({ view: "graph", area: "review" })).toEqual({ view: "graph" });
  });
});
