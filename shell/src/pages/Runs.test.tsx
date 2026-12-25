import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { Runs } from "./Runs";
import { ApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import type { Preset } from "../data/presets";
import type { RunDetail, RunSearchResult } from "../data/runs";
import { money } from "../ui";
import { daemonFetch, daemonState, project, renderApp, renderWithRouter } from "../test/harness";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();

  // A daemon that is up and authorising, for the one test below that mounts the
  // whole app and therefore has to get past the handshake.
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  localStorage.clear();
});

/**
 * The page inside a real router, and nothing else.
 *
 * `renderApp` would mount the connection gate, the rail and its three live
 * queries around every one of these assertions — a cost per test that buys
 * nothing here, and one this machine cannot pay nine times over without pushing
 * other suites past their timeouts. The one test that genuinely needs the whole
 * app is the one that navigates to a run, and it says so where it does it.
 */
function renderRuns(path = "/runs") {
  return renderWithRouter(<Runs />, { initialPath: path });
}

/**
 * The header's New run, which is the control that opens the dialog.
 *
 * Picked by `aria-haspopup` rather than by position: an empty index offers a
 * second "New run" inside its teaching block, and that one is a shortcut to the
 * same dialog rather than its owner.
 */
async function newRunButton(): Promise<HTMLElement> {
  const buttons = await screen.findAllByRole("button", { name: "New run" });
  const owner = buttons.find((button) => button.hasAttribute("aria-haspopup"));
  if (owner === undefined) throw new Error("no New run button opens the dialog");
  return owner;
}

async function openNewRun(): Promise<void> {
  fireEvent.click(await newRunButton());
  await screen.findByRole("dialog", { name: "New run" });
}

/* ------------------------------------------------------------- fixtures -- */

function row(overrides: Partial<RunSearchResult> = {}): RunSearchResult {
  return {
    id: 7,
    project_id: "alpha",
    status: "completed",
    mode: "real",
    created_at: "2026-08-17T09:00:00Z",
    completed_at: "2026-08-17T09:02:00Z",
    cost_usd: 0.0123,
    prompt_excerpt: "tidy the imports",
    ...overrides,
  };
}

function detail(overrides: Partial<RunDetail> = {}): RunDetail {
  return {
    id: 77,
    project_id: "alpha",
    status: "completed",
    gate_status: "passed",
    gate_exit_code: 0,
    gate_output: null,
    exit_code: 0,
    stdout: "done",
    stderr: null,
    session_id: "s-1",
    cost_usd: 0.5,
    input_tokens: 1200,
    output_tokens: 300,
    cache_read_tokens: 8000,
    num_turns: 3,
    context_fill: 40_000,
    steerable: false,
    successor_run_id: null,
    // The daemon sends both on every run response, so the fixture carries both.
    // Nothing on the index reads them — `RunDetail` is the detail route's shape
    // and this page fetches it for the launcher's sake — but a fixture that
    // omitted a field the type promises is a row that could not come back.
    authored_prompt_estimate: null,
    cli_own_estimate: null,
    // A loose run is a chain of one: its own leg.
    lineage: [
      {
        id: 77,
        status: "completed",
        num_turns: 3,
        started_at: null,
        ended_at: null,
        ended_because: null,
        gate_status: "passed",
        gate_exit_code: 0,
        exit_code: 0,
      },
    ],
    lineage_truncated: false,
    part_of: null,
    ...overrides,
  };
}

function preset(overrides: Partial<Preset> = {}): Preset {
  return {
    id: 3,
    name: "nightly",
    prompt: "run the nightly tidy",
    project_id: "alpha",
    cwd: null,
    mode: "worktree",
    created_at: "2026-08-17T09:00:00Z",
    updated_at: "2026-08-17T09:00:00Z",
    ...overrides,
  };
}

/**
 * The parsed search params off the router.
 *
 * The shared harness types its router down to `pathname` — everything built on
 * it so far only navigated — while the real object carries the validated search
 * beside it. Read through a widened view here rather than by widening the
 * harness, which is the shared floor and not this packet's to change.
 */
function searchOf(router: { state: { location: { pathname: string } } }): Record<string, unknown> {
  return (router.state.location as unknown as { search: Record<string, unknown> }).search;
}

interface RunsWorld {
  rows: RunSearchResult[];
  presets: Preset[];
  details: Record<number, RunDetail>;
  /** What `/autopilot/kill` answers. */
  killEngaged: boolean;
}

function world(overrides: Partial<RunsWorld> = {}): RunsWorld {
  return { rows: [], presets: [], details: {}, killEngaged: false, ...overrides };
}

/**
 * The runs slice's routes, over the foundation's responder.
 *
 * A local switch rather than an edit to `test/harness.tsx`, for the reason the
 * fleet's suite gives: the harness is the shared floor, and a page that teaches
 * it six routes of its own makes every other suite carry them. Anything this
 * does not know falls through, so `/projects` and `/autopilot/budget` still
 * answer.
 */
function runsFetch(state: RunsWorld): (path: string, init?: RequestInit) => Promise<unknown> {
  const shared = daemonFetch(
    daemonState({
      projects: [project({ project_id: "alpha" }), project({ project_id: "beta" })],
      kill: { engaged: state.killEngaged },
    }),
  );
  return async (path, init) => {
    if (init?.method !== undefined && init.method !== "GET") return await shared(path, init);
    if (path.startsWith("/runs?")) return state.rows;
    if (path === "/presets") return state.presets;
    const one = /^\/runs\/(\d+)$/.exec(path);
    if (one !== null) return state.details[Number(one[1])];
    // A 204 comes back through `apiFetch` as `undefined`, which is what "this
    // run has no live tail" looks like from the shell.
    if (/^\/runs\/\d+\/tail/.test(path)) return undefined;
    return await shared(path, init);
  };
}

/**
 * Every run row on the page.
 *
 * The index splits its rows into lists — the runs that need somebody, the ones
 * still moving, then one table per day — all named "Runs …", so a test that
 * counts rows counts across them instead of reading one list's children.
 */
function runRows(): HTMLElement[] {
  return screen
    .queryAllByRole("list", { name: /^Runs\b/ })
    .flatMap((list) => Array.from(list.children) as HTMLElement[]);
}

/** The rows, once the index has drawn at least one list of them. */
async function findRunRows(): Promise<HTMLElement[]> {
  await screen.findAllByRole("list", { name: /^Runs\b/ });
  return runRows();
}

/** The page header's headline sentence, which is plain text and not a live region. */
function headlineText(): string | null {
  return document.querySelector(".ui-page-headline")?.textContent ?? null;
}

/* -------------------------------------------------------------- filters -- */

describe("Runs - the filters live in the route", () => {
  it("writes a filter change into the search params, and the query key follows", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    const { router, queryClient } = await renderRuns();
    await screen.findByRole("heading", { level: 1, name: "Runs" });
    // Nothing is filtered to begin with, and the ceiling is asked for out loud
    // rather than left to the daemon's default.
    expect(daemon.apiFetch).toHaveBeenCalledWith("/runs?group=chat&chat_turns=hide&limit=50");

    fireEvent.click(screen.getByRole("button", { name: "More filters" }));
    fireEvent.change(await screen.findByLabelText("Other status"), {
      target: { value: "timed_out" },
    });

    // In the *location*, which is what makes a filtered list linkable and what
    // lets it survive opening a run and coming back. Component state would lose
    // it on every remount.
    await waitFor(() => {
      expect(searchOf(router)).toEqual({ status: "timed_out" });
    });

    // And the cache followed, under a key built from the same object the route
    // validated. Two filter sets sharing one entry is exactly how a list ends up
    // showing the previous filter's rows.
    await waitFor(() => {
      const entry = queryClient
        .getQueryCache()
        .find({ queryKey: keys.runs.search({ status: "timed_out", group: "chat", chatTurns: "hide", paged: "older" }), exact: true });
      expect(entry).toBeDefined();
    });
    expect(daemon.apiFetch).toHaveBeenCalledWith("/runs?status=timed_out&group=chat&chat_turns=hide&limit=50");
  });

  it("drops a filter that was cleared instead of asking for the empty string", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    const { router } = await renderRuns();
    fireEvent.click(await screen.findByRole("button", { name: "More filters" }));
    fireEvent.change(await screen.findByLabelText("Mode"), {
      target: { value: "worktree" },
    });
    await waitFor(() => expect(searchOf(router)).toEqual({ mode: "worktree" }));

    fireEvent.change(screen.getByLabelText("Mode"), { target: { value: "" } });

    // `?mode=` would ask the daemon for runs whose mode is the empty string and
    // get an empty list, which reads on screen as "there are no runs".
    await waitFor(() => expect(searchOf(router)).toEqual({}));
    expect(daemon.apiFetch).not.toHaveBeenCalledWith("/runs?mode=&limit=50");
  });

  it("a status chip writes its status into the route and says which one is in force", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    const { router } = await renderRuns();
    // The scope is one joined control of its own, beside the search group.
    const bar = await screen.findByRole("group", { name: "Status" });
    const failed = within(bar).getByRole("button", { name: "Failed" });
    expect(failed.getAttribute("aria-pressed")).toBe("false");

    fireEvent.click(failed);

    // The same route model as every other filter: a chip is a status, not a
    // second piece of state beside it.
    await waitFor(() => expect(searchOf(router)).toEqual({ status: "failed" }));
    expect(daemon.apiFetch).toHaveBeenCalledWith("/runs?status=failed&group=chat&chat_turns=hide&limit=50");
    await waitFor(() => {
      expect(within(bar).getByRole("button", { name: "Failed" }).getAttribute("aria-pressed")).toBe(
        "true",
      );
    });

    // Pressing it again is "all".
    fireEvent.click(within(bar).getByRole("button", { name: "Failed" }));
    await waitFor(() => expect(searchOf(router)).toEqual({}));
  });

  it("the search box writes its text into the route once typing rests", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    const { router } = await renderRuns();
    fireEvent.change(await screen.findByRole("searchbox", { name: "Search runs" }), {
      target: { value: "gate" },
    });

    await waitFor(() => expect(searchOf(router)).toEqual({ q: "gate" }));
  });

  it("an exact status the scopes do not cover opens More filters on arrival", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    await renderRuns("/runs?status=cancelled");

    // Otherwise the list would be narrowed by a control nobody can see.
    const more = await screen.findByRole("button", { name: "More filters" });
    expect(more.getAttribute("aria-expanded")).toBe("true");
    // In the badge's words, not the daemon's literal.
    const status = screen.getByLabelText("Other status") as HTMLSelectElement;
    expect(status.selectedOptions[0]?.textContent).toBe("cancelled");
    // The four scopes already offer these; a second place to pick them is the
    // duplicate the filter bar was cut down to remove.
    expect(
      Array.from(status.options).some((option) => option.textContent === "awaiting approval"),
    ).toBe(false);
    // And the filter in force is in sight, with a way to take it off.
    expect(screen.getByRole("button", { name: "Remove status filter: cancelled" })).toBeDefined();
  });
});

describe("Runs - the phone filter bar", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("keeps the search in the bar and moves the filters into the Filtro sheet", async () => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query.includes("40rem"),
      media: query,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    }));
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    const { router } = await renderRuns();
    await screen.findByRole("searchbox", { name: "Search runs" });
    // Nothing but the search and the one button is left on the bar.
    expect(screen.queryByRole("group", { name: "Status" })).toBeNull();
    expect(screen.queryByRole("button", { name: "More filters" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /^Filtro/ }));
    const dialog = await screen.findByRole("dialog", { name: "Filtro" });
    fireEvent.click(within(within(dialog).getByRole("group", { name: "Status" })).getByRole("button", { name: "Failed" }));

    await waitFor(() => expect(searchOf(router)).toEqual({ status: "failed" }));
  });
});

/* -------------------------------------------------------- conversations -- */

/** A folded conversation row, as `GET /runs?group=chat` sends it: the latest turn's columns plus the aggregates. */
function conversation(overrides: Partial<RunSearchResult> = {}): RunSearchResult {
  return row({
    id: 90,
    mode: "assistant",
    chat_id: "c-1",
    chat_title: "Refactor the gate",
    turns: 40,
    running_turns: 1,
    status: "running",
    completed_at: null,
    cost_usd: 3.2,
    prompt_excerpt: "latest turn",
    ...overrides,
  });
}

describe("Runs - conversations", () => {
  it("folds a conversation into one row that opens the chat", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [conversation(), row({ id: 7 })] })));

    await renderRuns();

    // One row each, in the lists the index splits them into (the running
    // conversation is lifted out of the history).
    expect((await findRunRows()).length).toBe(2);
    const link = screen.getByRole("link", { name: "Refactor the gate" });
    expect(link.getAttribute("href")).toBe("/chats/c-1");
    expect(screen.getByText("40 turns")).toBeDefined();
    expect(screen.getByText("1 running")).toBeDefined();
    expect(screen.getByText(money(3.2))).toBeDefined();
  });

  it("a run outside any conversation keeps its own row", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [conversation(), row({ id: 7 })] })));

    await renderRuns();

    const link = await screen.findByRole("link", { name: "tidy the imports" });
    expect(link.getAttribute("href")).toBe("/runs/7");
    expect(screen.getByText("run 7")).toBeDefined();
    expect(
      within(link.closest(".runs-row") as HTMLElement).queryByRole("button", { name: "Show turns" }),
    ).toBeNull();
  });

  it("expanding a conversation lists its turns, one click away", async () => {
    const base = runsFetch(world({ rows: [conversation()] }));
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path.startsWith("/runs?chat_id=c-1")
        ? [row({ id: 88, mode: "assistant", chat_id: "c-1", prompt_excerpt: "first turn" })]
        : await base(path, init),
    );

    await renderRuns();

    const show = await screen.findByRole("button", { name: "Show turns" });
    // Nothing is fetched for a conversation nobody opened.
    expect(daemon.apiFetch.mock.calls.some(([path]) => String(path).includes("chat_id="))).toBe(false);

    fireEvent.click(show);

    await screen.findByRole("list", { name: "Turns of Refactor the gate" });
    expect(screen.getByRole("link", { name: "first turn" }).getAttribute("href")).toBe("/runs/88");
    expect(daemon.apiFetch).toHaveBeenCalledWith("/runs?chat_id=c-1&limit=50");
    expect(screen.getByRole("button", { name: "Hide turns" }).getAttribute("aria-expanded")).toBe("true");
  });
  it("says so when a conversation has more turns than the list shows", async () => {
    const base = runsFetch(world({ rows: [conversation({ turns: 60 })] }));
    const listed = Array.from({ length: 50 }, (_, i) =>
      row({ id: 100 + i, mode: "assistant", chat_id: "c-1", prompt_excerpt: `turn ${i}` }),
    );
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path.startsWith("/runs?chat_id=c-1") ? listed : await base(path, init),
    );

    await renderRuns();
    fireEvent.click(await screen.findByRole("button", { name: "Show turns" }));

    await screen.findByRole("list", { name: "Turns of Refactor the gate" });
    expect(screen.getByText("showing the newest 50 of 60 turns")).toBeDefined();
  });
});

/* ----------------------------------------------------------------- list -- */

describe("Runs - the index", () => {
  it("shows a row per run and says when the list arrived at its ceiling", async () => {
    const many = Array.from({ length: 50 }, (_, index) => row({ id: index + 1 }));
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: many })));

    await renderRuns();

    expect((await findRunRows()).length).toBe(50);
    // A list that came back exactly at the ceiling may have been cut, and saying
    // so is the difference between "that is everything" and "that is the first
    // fifty".
    expect(screen.getByText(/showing the newest 50/)).toBeDefined();
    // And the headline counts the page, not the index.
    expect(headlineText()).toBe("the newest 50; none of them still moving");
  });

  it("loads the next older page under the list through the daemon's cursor", async () => {
    const newest = Array.from({ length: 50 }, (_, index) => row({ id: 100 - index }));
    const older = [row({ id: 40, prompt_excerpt: "an older run" })];
    const base = runsFetch(world({ rows: newest }));
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path.includes("before=") ? older : await base(path, init),
    );

    await renderRuns();

    const load = await screen.findByRole("button", { name: "Load older" });
    fireEvent.click(load);

    // The cursor is the last row on screen: the page older than run 51.
    await waitFor(() => {
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/runs?group=chat&chat_turns=hide&limit=50&before=51",
      );
    });
    expect(await screen.findByText("an older run")).toBeDefined();
    expect(runRows().length).toBe(51);
    // A short page is the end of the index: no button offers a page that is not there.
    expect(screen.queryByRole("button", { name: "Load older" })).toBeNull();
    expect(headlineText()).toBe("51 in the index; none of them still moving");
  });

  it("offers no older page when the newest one came back short", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    await renderRuns();

    await findRunRows();
    expect(screen.queryByRole("button", { name: "Load older" })).toBeNull();
    expect(screen.queryByText(/showing the newest/)).toBeNull();
  });

  it("says a failed Load older beside the list and keeps the rows it has", async () => {
    const newest = Array.from({ length: 50 }, (_, index) => row({ id: 100 - index }));
    const base = runsFetch(world({ rows: newest }));
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path.includes("before=")) throw new TypeError("Failed to fetch");
      return await base(path, init);
    });

    await renderRuns();

    fireEvent.click(await screen.findByRole("button", { name: "Load older" }));

    const alert = (await screen.findByText(/Could not load older runs/)).closest("[role=alert]") as HTMLElement;
    expect(alert).not.toBeNull();
    // The failure is this button's, not the list's: the rows stay and are not marked stale.
    expect(runRows().length).toBe(50);
    // And the note's own button is the retry.
    expect(within(alert).getByRole("button", { name: "Load older" })).toBeDefined();
  });

  it("keeps an empty filtered list apart from an empty machine", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [] })));

    await renderRuns("/runs?status=failed");

    expect(await screen.findByText(/Nothing matches those filters/)).toBeDefined();
    expect(screen.queryByText(/No runs yet/)).toBeNull();
  });

  it("an empty machine points at New run, and its own button opens the dialog", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [] })));

    await renderRuns();

    const teach = (await screen.findByText(/No runs yet/)).parentElement as HTMLElement;
    fireEvent.click(within(teach).getByRole("button", { name: "New run" }));
    expect(await screen.findByRole("dialog", { name: "New run" })).toBeTruthy();
  });

  it("the excerpt is the row's link and the run id is not one", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    await renderRuns();

    // What a run IS is the request it was given; the id is a handle you use
    // once you already know which run you want.
    const link = await screen.findByRole("link", { name: "tidy the imports" });
    expect(link.getAttribute("href")).toBe("/runs/7");
    expect(screen.queryByRole("link", { name: /run 7/ })).toBeNull();
    // The id is still on the row — demoted to metadata, not dropped.
    const [item] = await findRunRows();
    expect(item?.textContent).toContain("run 7");
  });

  it("every row states id, project, mode, time and cost, once each, in the header's column order", async () => {
    const rows = [row({ id: 7 }), row({ id: 8, status: "failed" })];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const items = await findRunRows();
    expect(items.length).toBe(2);
    for (const item of items) {
      // The state, the title (which carries the id) and the facts are the row's
      // own cells; the facts are one wrapper that the stylesheet dissolves into
      // the table's grid, so the header's columns are these cells in this order.
      expect(Array.from(item.children).map((cell) => cell.className)).toEqual([
        "runs-row-state",
        "runs-row-main",
        "runs-row-facts",
      ]);
      // Exactly one id: two would be how a column stops lining up with the row above.
      expect(item.querySelectorAll(".runs-row-id").length).toBe(1);
      const facts = item.querySelector(".runs-row-facts") as HTMLElement;
      expect(Array.from(facts.children).map((cell) => cell.className)).toEqual([
        "runs-row-project",
        "runs-row-mode",
        "ui-reading-time",
        "runs-row-cost",
      ]);
    }
  });

  it("states the column header once, over the first day, and dates each day", async () => {
    daemon.apiFetch.mockImplementation(
      runsFetch(
        world({
          rows: [
            row({ id: 9, created_at: "2026-08-18T12:00:00Z" }),
            row({ id: 8, created_at: "2026-08-17T12:30:00Z" }),
            row({ id: 7, created_at: "2026-08-17T12:00:00Z" }),
          ],
        }),
      ),
    );

    await renderRuns();

    const lists = await screen.findAllByRole("list", { name: /^Runs\b/ });
    // One table per day, newest day first, each under a heading that dates it.
    expect(lists.map((list) => list.children.length)).toEqual([1, 2]);
    expect(document.querySelectorAll(".runs-head").length).toBe(1);
    const heads = Array.from(document.querySelectorAll(".runs-day-head")).map(
      (head) => head.querySelector(".runs-day-date")?.textContent,
    );
    expect(heads).toEqual(["18 August", "17 August"]);
  });

  it("lifts runs that await approval or are moving above the history, and never draws one twice", async () => {
    const rows = [
      row({ id: 9, status: "running", completed_at: null, prompt_excerpt: "moving now" }),
      row({ id: 8, status: "awaiting_approval", completed_at: null, prompt_excerpt: "needs a yes" }),
      row({ id: 7, status: "completed", prompt_excerpt: "long done" }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const needs = await screen.findByRole("region", { name: "Needs you" });
    expect(within(needs).getByRole("link", { name: "needs a yes" })).toBeDefined();
    const moving = screen.getByRole("region", { name: "Moving" });
    expect(within(moving).getByRole("link", { name: "moving now" })).toBeDefined();
    const history = screen.getByRole("region", { name: "History" });
    expect(within(history).getByRole("link", { name: "long done" })).toBeDefined();
    // History holds what is left, not a second copy of the two above it.
    expect(within(history).queryByRole("link", { name: "needs a yes" })).toBeNull();
    expect(within(history).queryByRole("link", { name: "moving now" })).toBeNull();
    expect(screen.getAllByRole("link", { name: "moving now" }).length).toBe(1);
    expect(runRows().length).toBe(3);
  });

  it("a filtered list is one table: nothing is lifted out of the answer", async () => {
    const rows = [
      row({ id: 9, status: "running", completed_at: null, prompt_excerpt: "moving now" }),
      row({ id: 7, status: "completed", prompt_excerpt: "long done" }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns("/runs?q=now");

    await findRunRows();
    expect(screen.queryByRole("region", { name: "Moving" })).toBeNull();
    expect(screen.queryByRole("region", { name: "Needs you" })).toBeNull();
    expect(screen.queryAllByRole("list", { name: /^Runs\b/ }).length).toBe(1);
    expect(runRows().length).toBe(2);
  });

  it("counts what the loaded list holds beside each status segment", async () => {
    const rows = [
      row({ id: 9, status: "running", completed_at: null }),
      row({ id: 8, status: "running", completed_at: null }),
      row({ id: 7, status: "failed" }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const scope = await screen.findByRole("group", { name: "Status" });
    await waitFor(() => expect(within(scope).getByRole("button", { name: "Running 2" })).toBeDefined());
    expect(within(scope).getByRole("button", { name: "Failed 1" })).toBeDefined();
    // Nothing awaits approval: an empty segment is just its label.
    expect(within(scope).getByRole("button", { name: "Awaiting approval" })).toBeDefined();
  });

  it("a completed run shows its word and no badge, and every other state keeps one", async () => {
    const rows = [row({ id: 7, status: "completed" }), row({ id: 8, status: "failed" })];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const [done, broke] = (await findRunRows()).map(
      (item) => item.querySelector(".runs-row-state") as HTMLElement,
    );
    // The normal recedes: the column is coloured only where something happened.
    expect(done.querySelector(".ui-badge")).toBeNull();
    expect(done.textContent).toBe("completed");
    expect(broke.querySelector(".ui-badge")).not.toBeNull();
    expect(broke.textContent).toBe("failed");
  });

  it("a run the ledger never priced says so, and a priced one is money", async () => {
    const rows = [row({ id: 7, cost_usd: null }), row({ id: 8, cost_usd: 0.0123 })];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const costs = (await findRunRows()).map((item) => item.querySelector(".runs-row-cost")?.textContent);
    // Absent is not zero: "$0.00" would claim the run was free, which is a
    // different fact from nobody having priced it.
    expect(costs).toEqual(["cost not recorded", money(0.0123)]);
  });

  it("a run that has not settled has an empty cost cell, not a missing price", async () => {
    const rows = [
      row({ id: 7, status: "running", completed_at: null, cost_usd: null }),
      row({ id: 8, status: "awaiting_approval", completed_at: null, cost_usd: null }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const costs = (await findRunRows()).map((item) => item.querySelector(".runs-row-cost")?.textContent);
    // Nothing has been priced yet, which is not the ledger failing to record it.
    expect(costs).toEqual(["", ""]);
  });

  it("the third clause names runs and links to waiting", async () => {
    const rows = [
      row({ id: 7, status: "running" }),
      row({ id: 8, status: "completed" }),
      row({ id: 9, status: "awaiting_approval" }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    // Read through the link: `getByText` matches direct text-node children
    // only, and the clause the header must not hide is inside an anchor.
    const link = await screen.findByRole("link", {
      name: "1 run awaiting approval",
    });
    expect(link.getAttribute("href")).toBe("/waiting");
    expect(link.closest("p")?.textContent).toBe(
      "3 in the index; 1 still moving; 1 run awaiting approval",
    );
    // Not a live region: the index refetches on a timer, and a region around the
    // headline read every changed count aloud. Failures have their own roles.
    expect(link.closest("[role='status']")).toBeNull();
  });

  it("only a running run is still moving", async () => {
    const rows = [
      row({ id: 7, status: "running" }),
      row({ id: 8, status: "completed" }),
      row({ id: 9, status: "superseded" }),
      row({ id: 10, status: "awaiting_approval" }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    const link = await screen.findByRole("link", {
      name: "1 run awaiting approval",
    });
    expect(link.closest("p")?.textContent).toBe(
      "4 in the index; 1 still moving; 1 run awaiting approval",
    );
  });

  it("the headline counts failures, because that is what a glance is for", async () => {
    const rows = [
      row({ id: 7, status: "completed" }),
      row({ id: 8, status: "failed" }),
      row({ id: 9, status: "failed" }),
    ];
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows })));

    await renderRuns();

    await waitFor(() =>
      expect(headlineText()).toBe(
        "3 in the index; none of them still moving; 2 failed",
      ),
    );
  });
});

/* -------------------------------------------------------------- new run -- */

describe("Runs - New run", () => {
  it("opens from the header, takes focus to the prompt, and Escape hands it back", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    await renderRuns();
    const opener = await newRunButton();
    expect(screen.queryByRole("dialog")).toBeNull();

    // A real click focuses the button, which is what Radix hands focus back to; jsdom's does not.
    opener.focus();
    fireEvent.click(opener);

    await screen.findByRole("dialog", { name: "New run" });
    const prompt = screen.getByLabelText("Prompt");
    await waitFor(() => expect(document.activeElement).toBe(prompt));

    fireEvent.keyDown(prompt, { key: "Escape" });

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(opener));
  });

  it("keeps a half-written request across a close", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    await renderRuns();
    await openNewRun();
    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    await openNewRun();
    expect((screen.getByLabelText("Prompt") as HTMLTextAreaElement).value).toBe("tidy the imports");
  });

  it("Close does what Escape does", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ rows: [row()] })));

    await renderRuns();
    // Taken before the dialog opens: the page under it is hidden from the tree meanwhile.
    const opener = await newRunButton();
    opener.focus();
    await openNewRun();

    fireEvent.click(screen.getByRole("button", { name: "Close" }));

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(opener));
  });

  it("Start run waits for a prompt, and says why", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world()));

    await renderRuns();
    await openNewRun();

    const start = screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement;
    expect(start.disabled).toBe(true);
    // The reason is attached to the control, not only printed near it.
    const why = document.getElementById(start.getAttribute("aria-describedby") ?? "");
    expect(why?.textContent).toMatch(/what the run should do/);

    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });
    expect(start.disabled).toBe(false);

    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "   " } });
    expect(start.disabled).toBe(true);
  });

  it("a double click on Start run posts once, with an idempotency key", async () => {
    const answer = runsFetch(world());
    let release!: () => void;
    const slow = new Promise<void>((resolve) => {
      release = resolve;
    });
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/runs" && init?.method === "POST") {
        await slow;
        return { id: 93 };
      }
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();
    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });
    const start = screen.getByRole("button", { name: "Start run" });
    fireEvent.click(start);
    fireEvent.click(start);
    await new Promise((resolve) => setTimeout(resolve, 100));

    const posts = daemon.apiFetch.mock.calls.filter(
      ([path, init]) => path === "/runs" && (init as RequestInit | undefined)?.method === "POST",
    );
    expect(posts).toHaveLength(1);
    expect(new Headers((posts[0]?.[1] as RequestInit).headers).get("Idempotency-Key")).toBeTruthy();

    await act(async () => {
      release();
      await slow;
    });
  });

  it("starts in shadow, the mode that cannot act, unless somebody chooses otherwise", async () => {
    const answer = runsFetch(world());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/runs" && init?.method === "POST") return { id: 91 };
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();

    const modes = screen.getByRole("group", { name: "Mode" });
    expect((within(modes).getByRole("radio", { name: "shadow" }) as HTMLInputElement).checked).toBe(true);
    // Every choice carries its consequence where a screen reader will read it.
    const real = within(modes).getByRole("radio", { name: "real" });
    expect(document.getElementById(real.getAttribute("aria-describedby") ?? "")?.textContent).toMatch(
      /Nothing isolates it/,
    );

    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));

    await waitFor(() => {
      const posted = daemon.apiFetch.mock.calls.find(
        ([path, init]) => path === "/runs" && (init as RequestInit | undefined)?.method === "POST",
      );
      expect(JSON.parse((posted?.[1] as RequestInit).body as string)).toMatchObject({
        prompt: "tidy the imports",
        mode: "shadow",
      });
    });
  });

  it("starts in the project the list is filtered to", async () => {
    const answer = runsFetch(world());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/runs" && init?.method === "POST") return { id: 92 };
      return await answer(path, init);
    });

    await renderRuns("/runs?project=beta");
    await openNewRun();
    await waitFor(() =>
      expect((screen.getByLabelText("Project for this run") as HTMLSelectElement).value).toBe("beta"),
    );

    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));

    await waitFor(() => {
      const posted = daemon.apiFetch.mock.calls.find(
        ([path, init]) => path === "/runs" && (init as RequestInit | undefined)?.method === "POST",
      );
      expect(JSON.parse((posted?.[1] as RequestInit).body as string)).toMatchObject({ project_id: "beta" });
    });
  });

  it("choosing real says what it acts on and swaps Start run for a hold, so one click cannot start it", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world()));

    await renderRuns();
    await openNewRun();
    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });
    fireEvent.change(screen.getByLabelText("Working directory"), { target: { value: "C:/Projects/alpha" } });

    expect(screen.queryByText(/A real run acts on the files/)).toBeNull();
    fireEvent.click(within(screen.getByRole("group", { name: "Mode" })).getByRole("radio", { name: "real" }));

    const warning = screen.getByText(/A real run acts on the files in C:\/Projects\/alpha as they are/);
    const start = screen.getByRole("button", { name: "Start run" });
    expect(start.getAttribute("type")).toBe("button");
    expect(start.getAttribute("aria-describedby")?.split(" ")).toContain(warning.id);

    // A plain click, or Enter in a field, starts nothing.
    fireEvent.click(start);
    fireEvent.submit(start.closest("form") as HTMLFormElement);
    const posted = daemon.apiFetch.mock.calls.find(
      ([path, init]) => path === "/runs" && (init as RequestInit | undefined)?.method === "POST",
    );
    expect(posted).toBeUndefined();
  });

  it("says the kill switch will refuse the run, and leaves the button to the daemon", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ killEngaged: true })));

    await renderRuns();
    await openNewRun();
    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "tidy the imports" } });

    const note = await screen.findByText(
      "The kill switch is engaged: the background service will refuse this run until it is released.",
    );
    const start = screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement;
    // Still pressable: the reading here can be a poll behind the switch.
    expect(start.disabled).toBe(false);
    expect(start.getAttribute("aria-describedby")?.split(" ")).toContain(note.id);
  });

  it("says nothing about the kill switch while it is released", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ killEngaged: false })));

    await renderRuns();
    await openNewRun();

    // Wait for the switch to have been read, then assert the silence.
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/autopilot/kill"));
    expect(screen.queryByText(/kill switch is engaged/)).toBeNull();
  });
});

/* --------------------------------------------------------- new run: no -- */

describe("Runs - when the nucleo refuses to start one", () => {
  async function refuseStartWith(refusal: ApiRefusal): Promise<void> {
    const answer = runsFetch(world());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/runs" && init?.method === "POST") throw refusal;
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();
    fireEvent.change(screen.getByLabelText("Prompt"), {
      target: { value: "tidy the imports" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
  }

  it("reads a 409 as the kill switch, which is what the daemon actually sends", async () => {
    // Verified in `core/src/runs.rs`: `kill_switch_engaged` -> `Ok(true)` returns
    // CONFLICT. The old shell's comment said 503 for this and was wrong.
    await refuseStartWith(new ApiRefusal(409, "conflict", ""));

    const said = await screen.findByText(/kill switch is engaged/);
    // Not the shared floor's sentence for a 409 ("something about this has
    // already changed"), which explains nothing and offers no remedy.
    expect(said.textContent).not.toMatch(/already changed/);
  });

  it("reads a 503 as a switch that could not be read, not as an outage", async () => {
    // The same route's `Err(_)` arm: it fails CLOSED, so an unreadable switch
    // stops a run rather than starting one. "The part of the núcleo this needs
    // is not available" would send somebody to restart a daemon that is
    // answering perfectly well.
    await refuseStartWith(new ApiRefusal(503, "unavailable", ""));

    const said = await screen.findByText(/could not be read/);
    expect(said.textContent).not.toMatch(/is not available/);
    // Two things are read before a start and either can be the one that failed, so a body that
    // came back empty is answered with both rather than with a guess.
    expect(said.textContent).toMatch(/kill switch/);
    expect(said.textContent).toMatch(/autopilot mode/);
  });

  it("says which of the two could not be read when the daemon says so", async () => {
    // `create_run`'s second 503: a shadow or worktree run in a project whose autopilot mode it
    // could not read. It fails closed there too, and names the project in its own sentence.
    await refuseStartWith(
      new ApiRefusal(503, "unavailable", "`alpha`'s autopilot mode could not be read, so nothing was started"),
    );

    const said = await screen.findByText(/autopilot mode could not be read/);
    expect(said.textContent).toBe("`alpha`'s autopilot mode could not be read, so nothing was started");
  });

  it("tells a full project from the kill switch by the daemon's own sentence, though both are 409", async () => {
    // `create_run_reason` in `core/src/http.rs` writes the full project's sentence; the switch
    // writes its own. Same status, different prose, and the prose is what is shown.
    await refuseStartWith(
      new ApiRefusal(409, "conflict", "this project has no free slot right now, so nothing was started"),
    );

    const said = await screen.findByText(/no free slot right now/);
    expect(said.textContent).not.toMatch(/kill switch/);
  });

  it("has no sentence of its own for a 429, because this route never sends one", async () => {
    // `create_run` brakes on the kill switch and on a full project. It does not
    // brake on the budget: the ceilings pace proactive autonomy, and a person
    // sitting at the window asking for a run is not that. A branch here would
    // send people to raise a ceiling that is holding nothing.
    await refuseStartWith(new ApiRefusal(429, "too_many_requests", ""));

    const said = await screen.findByText(/a ceiling is holding this back/);
    // The shared floor's own words, verbatim - the page contributed nothing.
    expect(said.textContent).toBe("a ceiling is holding this back");
  });
});

/* -------------------------------------------------------------- presets -- */

describe("Runs - presets", () => {
  it("says the name is taken when a preset already has it", async () => {
    const answer = runsFetch(world());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/presets" && init?.method === "POST") {
        throw new ApiRefusal(409, "conflict", "");
      }
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();
    fireEvent.change(screen.getByLabelText("Prompt"), {
      target: { value: "tidy the imports" },
    });
    fireEvent.change(screen.getByLabelText("Preset name"), {
      target: { value: "nightly" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save as preset" }));

    // The remedy is to type a different name, which is not something anybody
    // works out from the word "conflict".
    const said = await screen.findByText(/that name is taken/);
    expect(said.textContent).not.toMatch(/already changed/);
  });

  it("goes to the run a preset started", async () => {
    const answer = runsFetch(
      world({ presets: [preset({ id: 3, name: "nightly" })], details: { 77: detail({ id: 77 }) } }),
    );
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/presets/3/run" && init?.method === "POST") return { id: 77 };
      return await answer(path, init);
    });

    // The whole app here, and only here: this is the assertion that the detail
    // route is really registered, so a stubbed destination would prove nothing.
    const { router } = await renderApp({ initialPath: "/runs" });
    await openNewRun();
    fireEvent.click(await screen.findByRole("button", { name: "Run nightly" }));

    // A preset that started something and said nothing about where it went is a
    // button with no visible effect. `findBy` and not `getBy`: the navigation
    // lands through react-query's zero-delay notification, one tick after the
    // mutation settles.
    expect(await screen.findByRole("heading", { level: 1, name: "Run 77" })).toBeDefined();
    expect(router.state.location.pathname).toBe("/runs/77");
  });

  it("a real-mode preset asks twice, and a worktree preset starts at once", async () => {
    const answer = runsFetch(
      world({
        presets: [
          preset({ id: 3, name: "nightly", mode: "worktree" }),
          preset({ id: 4, name: "tidy", mode: "real", cwd: "C:/Projects/alpha" }),
        ],
      }),
    );
    const started: string[] = [];
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      const run = /^\/presets\/(\d+)\/run$/.exec(path);
      if (run !== null && init?.method === "POST") {
        started.push(path);
        return { id: 100 + Number(run[1]) };
      }
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();

    // The row says where a real run will act before anybody presses anything.
    const presets = await screen.findByRole("list", { name: "Presets" });
    expect(presets.textContent).toContain("C:/Projects/alpha");

    fireEvent.click(within(presets).getByRole("button", { name: "Run tidy" }));
    // Armed, and nothing has run: the label now says what the second press does.
    // No subject appended: the name is on the row already, and appending it made the armed
    // label — and so the reserved width — the widest thing in the list.
    expect(await within(presets).findByRole("button", { name: "Run in real mode" })).toBeDefined();
    expect(started).toEqual([]);

    // Past the interlock's double-click dwell, the second press is a decision.
    await new Promise((resolve) => setTimeout(resolve, 350));
    fireEvent.click(within(presets).getByRole("button", { name: "Run in real mode" }));
    await waitFor(() => expect(started).toEqual(["/presets/4/run"]));

    fireEvent.click(within(presets).getByRole("button", { name: "Run nightly" }));
    await waitFor(() => expect(started).toEqual(["/presets/4/run", "/presets/3/run"]));
  });

  it("deleting a preset is a quiet interlock, not red at rest", async () => {
    daemon.apiFetch.mockImplementation(runsFetch(world({ presets: [preset({ name: "nightly" })] })));

    await renderRuns();
    await openNewRun();

    const remove = await screen.findByRole("button", { name: "Delete nightly" });
    expect(remove.className).toContain("ui-button-quiet");
    expect(remove.className).not.toContain("ui-button-danger");
  });

  it("deleting a preset hides it at once and Undo brings it back without a request", async () => {
    const answer = runsFetch(world({ presets: [preset({ id: 3, name: "nightly" })] }));
    const deletes: string[] = [];
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/presets/3" && init?.method === "DELETE") {
        deletes.push(path);
        return undefined;
      }
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();
    fireEvent.click(await screen.findByRole("button", { name: "Delete nightly" }));

    expect(await screen.findByText("Deleted preset nightly")).toBeDefined();
    expect(screen.queryByRole("button", { name: "Delete nightly" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /^undo$/i }));

    expect(await screen.findByRole("button", { name: "Delete nightly" })).toBeDefined();
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(deletes).toEqual([]);
  });

  it("a deleted preset is only removed on the daemon once the Undo window closes", async () => {
    const answer = runsFetch(world({ presets: [preset({ id: 3, name: "nightly" })] }));
    const deletes: string[] = [];
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path === "/presets/3" && init?.method === "DELETE") {
        deletes.push(path);
        return undefined;
      }
      return await answer(path, init);
    });

    await renderRuns();
    await openNewRun();
    fireEvent.click(await screen.findByRole("button", { name: "Delete nightly" }));
    await screen.findByText("Deleted preset nightly");
    expect(deletes).toEqual([]);

    await waitFor(() => expect(deletes).toEqual(["/presets/3"]), { timeout: 9000 });
  }, 15000);

  describe("router trail", () => {
    // The router's report across all runs moved to System -> Health; what stays
    // here is the per-row trail: what ran, as a column, and the advice only
    // where it differs.
    it("shows what ran as a cell of the row's facts and, in shadow, the advice that differed", async () => {
      daemon.apiFetch.mockImplementation(
        runsFetch(
          world({
            rows: [
              row({
                id: 1, runner: "claude", model: "sonnet", effort: "high", route_mode: "shadow",
                advised_runner: "claude", advised_model: "haiku", advised_effort: "low",
              }),
              row({
                id: 2, prompt_excerpt: "same", runner: "claude", model: "opus", effort: "low", route_mode: "shadow",
                advised_runner: "claude", advised_model: "opus", advised_effort: "low",
              }),
              row({ id: 3, prompt_excerpt: "old run" }),
            ],
          }),
        ),
      );
      await renderRuns();
      const ran = await screen.findByText("sonnet · high");
      // Among the row's facts, beside the project and the cost, not on a line of its own.
      expect(ran.closest(".runs-row-facts")).not.toBeNull();
      expect(ran.className).toContain("runs-row-ran");
      expect(screen.getByText("opus · low").closest(".runs-row-facts")).not.toBeNull();
      const advice = screen.getByText("→ router: haiku · low");
      expect(advice.closest(".runs-row-facts")).toBeNull();
      expect(screen.getAllByText(/^→ router:/)).toHaveLength(1);
    });

    it("draws no line of its own for a row whose advice matched, and no panel on this page", async () => {
      daemon.apiFetch.mockImplementation(
        runsFetch(
          world({
            rows: [
              row({
                id: 2, runner: "claude", model: "opus", effort: "low", route_mode: "shadow",
                advised_runner: "claude", advised_model: "opus", advised_effort: "low",
              }),
            ],
          }),
        ),
      );
      await renderRuns();
      await screen.findByText("opus · low");
      expect(document.querySelector(".runs-row-route")).toBeNull();
      expect(screen.queryByText(/Router \(last/)).toBeNull();
      expect(daemon.apiFetch).not.toHaveBeenCalledWith(expect.stringContaining("/route/report"));
    });
  });
});

/* ------------------------------------------------------------- account -- */

describe("Runs - account", () => {
  it("names the account a run ran under beside its id, and nothing for a run without one", async () => {
    daemon.apiFetch.mockImplementation(
      runsFetch(
        world({
          rows: [
            row({ id: 7, account_id: "claude:1a2b3c4d" }),
            row({ id: 8, account_id: null }),
          ],
        }),
      ),
    );

    await renderRuns();

    const items = await findRunRows();
    expect(items.length).toBe(2);
    const accountOf = (item: Element) =>
      item.querySelector(".runs-row-sub .runs-row-account")?.textContent ?? null;
    const byId = (id: number) =>
      items.find((item) => item.querySelector(".runs-row-id")?.textContent === `run ${id}`) as Element;
    expect(accountOf(byId(7))).toBe("claude:1a2b3c4d");
    expect(accountOf(byId(8))).toBeNull();
  });
});

/* ---------------------------------------------------------- chat turns -- */

describe("Runs - chat turns", () => {
  it("hides chat turns by default, shows them on request, and tags a run a chat started", async () => {
    daemon.apiFetch.mockImplementation(
      runsFetch(
        world({
          rows: [
            row({ id: 9, launched_by_chat_id: "c-1", launched_by_chat_title: "Refactor the gate" }),
          ],
        }),
      ),
    );

    const { router } = await renderRuns();
    await screen.findByRole("heading", { level: 1, name: "Runs" });
    expect(daemon.apiFetch).toHaveBeenCalledWith("/runs?group=chat&chat_turns=hide&limit=50");

    const origin = await screen.findByRole("link", { name: "from chat Refactor the gate" });
    expect(origin.getAttribute("href")).toBe("/chats/c-1");

    // The default is not a filter: nothing offers to clear it.
    expect(screen.queryByRole("button", { name: /^Clear \d+ filters?$/ })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "More filters" }));
    fireEvent.click(screen.getByRole("switch", { name: "Show chat turns" }));
    await waitFor(() => {
      expect(searchOf(router)).toEqual({ chats: "show" });
    });
    await waitFor(() => {
      expect(daemon.apiFetch).toHaveBeenCalledWith("/runs?group=chat&limit=50");
    });
  });
});
