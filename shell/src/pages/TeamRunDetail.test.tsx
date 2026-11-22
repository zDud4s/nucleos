import { act } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import {
  Outlet,
  RouterProvider,
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
} from "@tanstack/react-router";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { TeamRunDetail } from "./TeamRunDetail";
import { createAppQueryClient } from "../app/queryClient";
import { ApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import { POLL } from "../data/poll";
import type { TeamAction, TeamItem, TeamRunView } from "../data/teams";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  localStorage.clear();
});

/* ------------------------------------------------------------ fixtures -- */

function teamRunView(overrides: Partial<TeamRunView> = {}): TeamRunView {
  return {
    id: "run-1",
    team_id: "atendimento",
    request: "clear the backlog",
    workspace: "teams/atendimento/run-1",
    state: "working",
    director_node: "planning",
    director_run_id: null,
    round: 1,
    next_ordinal: 1,
    dry_rounds: 0,
    plan_retries: 0,
    replanned: "no",
    outcome: null,
    why: null,
    created_at: "2026-08-18T09:00:00Z",
    updated_at: "2026-08-18T09:00:00Z",
    finished_at: null,
    trigger_id: null,
    parent_id: null,
    root_id: "run-1",
    depth: 0,
    items: [],
    cost_usd: 0,
    ...overrides,
  };
}

function teamItem(overrides: Partial<TeamItem> = {}): TeamItem {
  return {
    ordinal: 1,
    round: 1,
    agent_id: "ana",
    description: "read the mailbox",
    state: "done",
    run_id: null,
    output_path: null,
    ...overrides,
  };
}

function teamAction(overrides: Partial<TeamAction> = {}): TeamAction {
  return {
    id: 1,
    team_run_id: "run-1",
    ordinal: null,
    kind: "send_email",
    payload: JSON.stringify({ to: "cliente@example.com" }),
    why: "answer the open ticket",
    proposal_id: null,
    state: "pending",
    error: null,
    created_at: "2026-08-18T09:00:00Z",
    executed_at: null,
    ...overrides,
  };
}

/** The team-run routes, over mutable state — the `Council.test.tsx` shape. */
function teamRunFetch(
  views: Record<string, TeamRunView>,
  actions: Record<string, TeamAction[]> = {},
  opts: { onCancel?: (id: string) => unknown } = {},
): (path: string, init?: RequestInit) => Promise<unknown> {
  return async (path, init) => {
    const cancelMatch = /^\/team-runs\/([^/]+)\/cancel$/.exec(path);
    if (cancelMatch !== null && init?.method === "POST") {
      if (opts.onCancel !== undefined) return opts.onCancel(cancelMatch[1]);
      return undefined;
    }
    const actionsMatch = /^\/team-runs\/([^/]+)\/actions$/.exec(path);
    if (actionsMatch !== null) return actions[actionsMatch[1]] ?? [];
    if (init?.method === "DELETE") return undefined;
    const detailMatch = /^\/team-runs\/([^/]+)$/.exec(path);
    if (detailMatch !== null) {
      const view = views[detailMatch[1]];
      if (view === undefined) throw new ApiRefusal(404, "not_found", "no such run");
      return view;
    }
    return undefined;
  };
}

/**
 * A local two-route router only — `/team-runs/$runId` plus `/teams` as the
 * navigation target. No `renderApp` anywhere in this file: it mounts the
 * gate, the rail and its own live queries around every assertion, and this
 * machine cannot pay for that more than once per file.
 */
async function renderTeamRunDetail(initialPath: string) {
  const queryClient = createAppQueryClient();
  const rootRoute = createRootRoute({ component: () => <Outlet /> });
  const routes = [
    createRoute({ getParentRoute: () => rootRoute, path: "/team-runs/$runId", component: TeamRunDetail }),
    createRoute({ getParentRoute: () => rootRoute, path: "/teams", component: () => <p>Teams index</p> }),
  ];
  const router = createRouter({
    routeTree: rootRoute.addChildren(routes),
    history: createMemoryHistory({ initialEntries: [initialPath] }),
    defaultPreload: false,
  });

  await router.load();
  const result = render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  return { ...result, router, queryClient };
}

/* ------------------------------------------------------------------ rounds -- */

describe("TeamRunDetail - rounds and actions", () => {
  it("draws each round with its items and the actions the team asked for", async () => {
    const run = teamRunView({
      id: "run-1",
      items: [
        teamItem({ ordinal: 2, round: 1, agent_id: "bruno", description: "second in round one" }),
        teamItem({ ordinal: 1, round: 1, agent_id: "ana", description: "first in round one" }),
        teamItem({ ordinal: 1, round: 2, agent_id: "carla", description: "first in round two" }),
      ],
    });
    const action = teamAction({ id: 9, team_run_id: "run-1", kind: "send_email" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }, { "run-1": [action] }));

    await renderTeamRunDetail("/team-runs/run-1");

    // The activity is newest first: the later item of a round comes before the earlier one.
    const round1 = await screen.findByRole("list", { name: "Round 1" });
    const round1Items = within(round1).getAllByRole("listitem");
    expect(round1Items.map((item) => item.textContent?.includes("first in round one"))).toEqual([false, true]);

    const round2 = screen.getByRole("list", { name: "Round 2" });
    expect(within(round2).getByText("first in round two")).toBeDefined();

    // ...and so is the round: round 2 is listed above round 1.
    expect(round2.compareDocumentPosition(round1) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // The actions are in the right column, after the activity in reading order.
    const activityHeading = screen.getByRole("heading", { level: 2, name: "Activity" });
    const actionsHeading = await screen.findByRole("heading", { level: 2, name: "Actions" });
    expect(activityHeading.compareDocumentPosition(actionsHeading) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(within(screen.getByRole("list", { name: "Actions" })).getByText("send_email")).toBeDefined();
  });
});

/* --------------------------------------------------------------- stopped -- */

describe("TeamRunDetail - a run stopped at a ceiling", () => {
  it("shows a stopped run with the núcleo's reason and never the look of a failure", async () => {
    const run = teamRunView({
      id: "run-1",
      state: "stopped",
      outcome: "stopped",
      why: "the team's ceiling of $5.00 is spent ($5.12)",
    });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    fireEvent.click(await screen.findByRole("button", { name: "About the outcome" }));
    expect(await screen.findByText("the team's ceiling of $5.00 is spent ($5.12)")).toBeDefined();
    expect(document.querySelector(".ui-badge-danger")).toBeNull();
    expect(screen.queryByText(/fail/i)).toBeNull();
  });
});

/* --------------------------------------------------------------- actions -- */

describe("TeamRunDetail - a refused action vs a failed one", () => {
  it("separates an action the owner refused from one that failed", async () => {
    const run = teamRunView({ id: "run-1" });
    const refused = teamAction({ id: 1, kind: "send_email", state: "failed", error: "rejected" });
    const failed = teamAction({ id: 2, kind: "file_document", state: "failed", error: "smtp refused the message" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }, { "run-1": [refused, failed] }));

    await renderTeamRunDetail("/team-runs/run-1");

    const actionsList = await screen.findByRole("list", { name: "Actions" });
    // Direct children only: each action card nests its own `<ul>` of payload
    // fields, and `getAllByRole("listitem")` would recurse into those too.
    const cards = Array.from(actionsList.children) as HTMLElement[];
    expect(cards).toHaveLength(2);

    const refusedCard = cards.find((card) => card.textContent?.includes("send_email"));
    const failedCard = cards.find((card) => card.textContent?.includes("file_document"));
    if (refusedCard === undefined || failedCard === undefined) throw new Error("missing an action card");

    expect(within(refusedCard).getByText("refused by you")).toBeDefined();
    expect(within(refusedCard).queryByText("failed")).toBeNull();
    expect(within(failedCard).getByText("failed")).toBeDefined();
  });
});

/* ---------------------------------------------------------------- origin -- */

describe("TeamRunDetail - where a run came from", () => {
  it("names who started the run and links to the run it came from", async () => {
    const run = teamRunView({ id: "run-2", parent_id: "run-1", root_id: "run-1" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-2": run }));

    await renderTeamRunDetail("/team-runs/run-2");

    const link = await screen.findByRole("link", { name: "the run it came from" });
    expect(link.getAttribute("href")).toBe("/team-runs/run-1");
  });
});

/* ------------------------------------------------------------------- cost -- */

describe("TeamRunDetail - cost", () => {
  it("shows this run's own cost and does not invent the chain's", async () => {
    const run = teamRunView({ id: "run-2", root_id: "run-1", cost_usd: 1.25 });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-2": run }));

    await renderTeamRunDetail("/team-runs/run-2");

    // `money()` and not a raw `toFixed(4)`: `$1.2400` was this page's own convention for
    // a spend, and every other figure in the app is written by the one formatter — two
    // conventions for money is how a reader learns to distrust both.
    const label = await screen.findByText("Cost", { selector: "dt" });
    const figure = label.parentElement?.querySelector("dd");
    expect(figure?.textContent).toBe("$1.25");
  });

  it("keeps the cost fact non-clickable", async () => {
    const run = teamRunView({ id: "run-2", parent_id: "run-1", root_id: "run-1", cost_usd: 1.25 });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-2": run }));

    await renderTeamRunDetail("/team-runs/run-2");

    const costRow = (await screen.findByText("Cost", { selector: "dt" })).parentElement as HTMLElement;
    expect(within(costRow).queryByRole("link")).toBeNull();
    expect(screen.getAllByRole("link", { name: "see the root" })).toHaveLength(1);
  });
});

/* --------------------------------------------------------------- headline -- */

describe("TeamRunDetail - what the page is about", () => {
  /**
   * A8's sibling, and the reason the whole packet exists: the heading rank belongs to
   * the page's SUBJECT. Every team run answered to the heading "Team run", which is the
   * one thing a reader already knew — they clicked a run to get here. What tells this run
   * from the last one is the sentence somebody typed, and it was two ranks down in the
   * muted headline.
   */
  it('the request is the heading and "Team run" is the crumb', async () => {
    const run = teamRunView({ id: "run-1", request: "clear the backlog" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    const heading = await screen.findByRole("heading", { level: 1 });
    expect(heading.textContent).toBe("clear the backlog");
    expect(screen.queryByRole("heading", { level: 1, name: "Team run" })).toBeNull();

    // The page's kind, and the way back out of it, above the title rather than under the
    // last panel — which is where "Back to the teams" was, reachable only by somebody who
    // had already read everything they came for.
    const crumb = document.querySelector(".ui-crumb");
    expect(crumb?.textContent).toContain("Team run");
  });

  /**
   * One noun, and one glyph. The rail calls this place Teams; the crumb called it
   * Departments, and the arrow it drew was a `·` that a screen reader read out.
   */
  it("the crumb says Teams and links to the console", async () => {
    const run = teamRunView({ id: "run-1", request: "clear the backlog" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");
    await screen.findByRole("heading", { level: 1, name: "clear the backlog" });

    const crumb = document.querySelector(".ui-crumb") as HTMLElement;
    // The accessible name is the word alone: the arrow is `aria-hidden`, so this fails
    // the moment somebody folds a glyph back into the link's text.
    const back = within(crumb).getByRole("link", { name: "Teams" });
    expect(back.getAttribute("href")).toBe("/teams");
    expect(crumb.textContent).not.toContain("Departments");
  });

  /**
   * Cancel ends the work; Delete ends the record of it, and its folder with it. They
   * were the same red, the same size and one corner apart, which made the difference
   * between them a matter of aim. Delete is now a quiet control at the foot of the
   * right column.
   */
  it("offers only Cancel, in the header, while the run is live", async () => {
    const run = teamRunView({ id: "run-1", state: "working" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    const cancel = await screen.findByRole("button", { name: "Cancel" });
    expect(cancel.closest("header.ui-page-header")).not.toBeNull();
    expect(screen.queryByRole("button", { name: "Delete run" })).toBeNull();
  });

  it("offers only Delete, in the header, on an ended run", async () => {
    const run = teamRunView({ id: "run-2", state: "done" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-2": run }));

    await renderTeamRunDetail("/team-runs/run-2");

    const remove = await screen.findByRole("button", { name: "Delete run" });
    expect(remove.closest("header.ui-page-header")).not.toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  });

  it("deletes the run only after the confirmation, then returns to the teams", async () => {
    const run = teamRunView({ id: "run-1", state: "done" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    // A click with no hold behind it only arms the control (the assistive-technology path).
    fireEvent.click(await screen.findByRole("button", { name: "Delete run" }));
    expect(daemon.apiFetch.mock.calls.some(([, init]) => init?.method === "DELETE")).toBe(false);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 350));
    });
    fireEvent.click(await screen.findByRole("button", { name: /delete it, and its folder/i }));

    expect(await screen.findByText("Teams index")).toBeDefined();
    expect(
      daemon.apiFetch.mock.calls.some(([path, init]) => path === "/team-runs/run-1" && init?.method === "DELETE"),
    ).toBe(true);
  });
});

describe("TeamRunDetail - two columns", () => {
  it("shows the running item as Now and the members with their states", async () => {
    const run = teamRunView({
      id: "run-1",
      items: [
        teamItem({ ordinal: 1, round: 1, agent_id: "ana", description: "pull the ledger", state: "done" }),
        teamItem({ ordinal: 1, round: 2, agent_id: "bruno", description: "match them", state: "running" }),
        teamItem({ ordinal: 2, round: 2, agent_id: "carla", description: "check them", state: "pending" }),
      ],
    });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    const now = await screen.findByRole("region", { name: "Now" });
    expect(within(now).getByText("bruno")).toBeDefined();
    expect(within(now).getByText("match them")).toBeDefined();

    const members = screen.getByRole("heading", { level: 2, name: "Members" }).closest("section") as HTMLElement;
    expect(within(members).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      "anadone",
      "brunorunning",
      "carlanot started",
    ]);
  });

  it("labels the newest item Latest when nothing is running", async () => {
    const run = teamRunView({
      id: "run-1",
      state: "done",
      items: [teamItem({ ordinal: 1, round: 1, agent_id: "ana", description: "all done", state: "done" })],
    });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    expect(await screen.findByRole("region", { name: "Latest" })).toBeDefined();
    expect(screen.queryByRole("region", { name: "Now" })).toBeNull();
  });

  it("counts the actions waiting on a decision", async () => {
    const run = teamRunView({ id: "run-1" });
    const waiting = teamAction({ id: 1, proposal_id: 7 });
    const free = teamAction({ id: 2, kind: "file_document", proposal_id: null });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }, { "run-1": [waiting, free] }));

    await renderTeamRunDetail("/team-runs/run-1");

    expect(await screen.findByText("1 waiting")).toBeDefined();
  });
});

/* --------------------------------------------------------------- cadence -- */

describe("TeamRunDetail - the run's cadence", () => {
  it("stops polling once the run has ended", async () => {
    const liveRun = teamRunView({ id: "run-1", state: "working" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": liveRun }));

    const { queryClient } = await renderTeamRunDetail("/team-runs/run-1");
    await screen.findByRole("heading", { level: 1, name: "clear the backlog" });

    function computedInterval(): number | false {
      const query = queryClient.getQueryCache().find({ queryKey: keys.teams.run("run-1"), exact: true });
      if (query === undefined) throw new Error("no cached query for run-1");
      // `refetchInterval` lives on `QueryObserverOptions`, not on the narrower
      // `QueryOptions` type `Query.options` is typed as.
      const option = (
        query.options as {
          refetchInterval?: number | false | ((q: typeof query) => number | false | undefined);
        }
      ).refetchInterval;
      if (typeof option !== "function") throw new Error("refetchInterval is not a function here");
      return option(query) ?? false;
    }

    expect(computedInterval()).toBe(POLL.queue);

    const doneRun = teamRunView({ id: "run-1", state: "done", outcome: "done" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": doneRun }));
    await act(async () => {
      await queryClient.refetchQueries({ queryKey: keys.teams.run("run-1") });
    });
    expect(await screen.findByText("delivered")).toBeDefined();

    expect(computedInterval()).toBe(false);
  });
});

/* -------------------------------------------------------------------- 404 -- */

describe("TeamRunDetail - cancelling an already-ended run", () => {
  it("reads a cancel that answers 404 as a run that had already ended", async () => {
    const run = teamRunView({ id: "run-1", state: "working" });
    daemon.apiFetch.mockImplementation(
      teamRunFetch({ "run-1": run }, {}, {
        onCancel: () => {
          throw new ApiRefusal(404, "not_found", "team not found");
        },
      }),
    );

    await renderTeamRunDetail("/team-runs/run-1");

    // Cancel is a hold: a click with no hold behind it arms it, and a second click after the
    // dwell confirms (the assistive-technology path of the interlock).
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 350));
    });
    fireEvent.click(await screen.findByRole("button", { name: /cancel this run now/i }));

    expect(await screen.findByText(/already ended/i)).toBeDefined();
    expect(screen.queryByText("team not found")).toBeNull();
  });
});

describe("TeamRunDetail - reading the run", () => {
  it("says what the director is doing in words, and keeps the raw node in the tooltip", async () => {
    const run = teamRunView({ id: "run-1", state: "working", director_node: "replanning" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    const phrase = await screen.findByText("changing the plan");
    expect(phrase.getAttribute("title")).toBe("replanning");
  });

  it("keeps the outcome behind an info mark beside the badge, not as a line of prose", async () => {
    const run = teamRunView({ id: "run-1", state: "stopped", why: "the team's ceiling of $5.00 is spent ($5.12)" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    const mark = await screen.findByRole("button", { name: "About the outcome" });
    expect(screen.queryByText("the team's ceiling of $5.00 is spent ($5.12)")).toBeNull();
    fireEvent.click(mark);
    expect(await screen.findByText("the team's ceiling of $5.00 is spent ($5.12)")).toBeDefined();
  });

  it("shows a live run as a dot with the words in its title, not a line", async () => {
    const run = teamRunView({ id: "run-1", state: "working" });
    daemon.apiFetch.mockImplementation(teamRunFetch({ "run-1": run }));

    await renderTeamRunDetail("/team-runs/run-1");

    const live = await screen.findByRole("status", { name: "Live" });
    expect(live.getAttribute("title")).toMatch(/^Live · updated /);
    expect(screen.queryByText(/updated/)).toBeNull();
  });
});
