import { afterEach, beforeAll, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { NAV_PATHS } from "./app/nav";
import { createAppQueryClient } from "./app/queryClient";
import { DETAIL_ROUTES, PAGES, createAppRouter } from "./router";
import { Bench } from "./team/Bench";
import { daemonFetch, daemonState, renderApp } from "./test/harness";
import { stubSurface } from "./diagrams/living/view/testing";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ hide: vi.fn().mockResolvedValue(undefined) }) }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("./data/client", async (original) => ({
  ...(await original<typeof import("./data/client")>()),
  ...daemon,
}));

// The lazy pages in `router.tsx` pull their module graph through vite's transform on first
// import; under full-suite load that cold import outran `findByRole`'s timeout. Import them once
// here with their own budget so `lazy()` resolves from the module cache.
beforeAll(async () => {
  await Promise.all([import("./pages/Brain"), import("./pages/Operation")]);
}, 120_000);

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();

  // A daemon that is up and authorising, so the gate lets the shell render and
  // the test is about routing rather than about the handshake.
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  daemon.apiFetch.mockImplementation(daemonFetch(daemonState()));
});

describe("the app router", () => {
  it("builds exactly one route per navigation item", () => {
    // The nav table is the route list. This is what stops the app growing a
    // page that is unreachable, or a sidebar entry that leads nowhere.
    const router = createAppRouter();
    // Read through a loose view: the route tree is built from an array, so the
    // library's inference collapses `fullPath` to the root's literal type and a
    // direct comparison would be a type error about a value that is really there.
    const byId = router.routesById as unknown as Record<string, { fullPath?: string }>;
    const paths = Object.values(byId).map((route) => route.fullPath);

    for (const path of NAV_PATHS) expect(paths).toContain(path);
  });

  it("redirects the retired /learned page to the Brain", async () => {
    daemon.apiFetch.mockImplementation(daemonFetch(daemonState()));
    const { router } = await renderApp({ initialPath: "/learned" });

    await waitFor(() => expect(router.state.location.pathname).toBe("/brain"));
    // Wait for the lazy Brain chunk too, so it settles here rather than running
    // on into the next test. Its module is preloaded in `beforeAll`.
    expect(await screen.findByRole("heading", { level: 1, name: "Brain" }, { timeout: 10_000 })).toBeDefined();
  });

  it("redirects the retired /trees page to Operação's tree layer", async () => {
    daemon.apiFetch.mockImplementation(daemonFetch(daemonState()));
    const { router } = await renderApp({ initialPath: "/trees" });

    await waitFor(() => expect(router.state.location.pathname).toBe("/operation"));
    expect(router.state.location.search).toEqual({ layer: "trees" });
  });

  it("redirects the retired /fleet page to Operação's agent sessions", async () => {
    const { router } = await renderApp({ initialPath: "/fleet" });

    await waitFor(() => expect(router.state.location.pathname).toBe("/operation"));
    expect(router.state.location.search).toEqual({ layer: "agents" });
  });

  it("navigates between two pages with the shell intact", async () => {
    // The bare address is the living logo, which draws on a canvas the test DOM does not have.
    stubSurface();
    onTestFinished(() => void vi.restoreAllMocks());
    const { router } = await renderApp({ initialPath: "/operation" });

    // A cold lazy page import is slow under full-suite load.
    expect(await screen.findByRole("heading", { level: 1, name: "Operação" }, { timeout: 10_000 })).toBeDefined();
    expect(screen.getByRole("navigation", { name: "Sections" })).toBeDefined();

    fireEvent.click(screen.getByRole("link", { name: "Runs" }));

    expect(await screen.findByRole("heading", { level: 1, name: "Runs" }, { timeout: 10_000 })).toBeDefined();
    expect(router.state.location.pathname).toBe("/runs");
    // The page changed and nothing around it did: the rail, the connection line
    // and the kill switch are the same DOM they were before the click.
    expect(screen.getByRole("navigation", { name: "Sections" })).toBeDefined();
    expect(screen.getByRole("button", { name: /kill switch/i })).toBeDefined();
    expect(screen.queryByRole("heading", { level: 1, name: "Operação" })).toBeNull();
  });

  /**
   * The invariant the error boundary exists for, asserted at the router rather
   * than at the component.
   *
   * `RouteError.test.tsx` proves the boundary renders what it should when it is
   * handed an error. It cannot prove the thing that actually mattered: that the
   * boundary is mounted *below* the shell, so a page that throws takes the page
   * and nothing else. Wired one level too high — on the root route — every one
   * of these assertions fails while the component's own test stays green.
   */
  it("keeps the rail and the kill switch when a page throws", async () => {
    const router = createAppRouter("/files");
    // The same loose view as above: the tree is built from an array, so inference has nothing
    // literal to return.
    const byId = router.routesById as unknown as Record<
      string,
      { options: { component: unknown } }
    >;
    byId["/files"].options.component = () => {
      throw new Error("boom in the page");
    };

    // React writes the caught error to the console on its way to the boundary.
    // That is correct of React and noise here — the throw is the fixture.
    const quiet = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      await router.load();
      render(
        <QueryClientProvider client={createAppQueryClient()}>
          <RouterProvider router={router} />
        </QueryClientProvider>,
      );

      expect((await screen.findByRole("alert")).textContent).toContain("boom in the page");
      // And the shell around it, asserted with the same two queries the case
      // above uses for a page that did NOT throw.
      expect(screen.getByRole("navigation", { name: "Sections" })).toBeDefined();
      expect(screen.getByRole("button", { name: /kill switch/i })).toBeDefined();
    } finally {
      quiet.mockRestore();
    }
  });

  it("has a real page for every navigation item, with no placeholder left", () => {
    // The invariant asserted directly: every nav path has a real page.
    for (const path of NAV_PATHS) expect(PAGES[path]).toBeDefined();

    // And the two detail routes this slice added, which no NAV_PATH covers —
    // `/team-runs` is not a navigation item at all.
    const router = createAppRouter();
    const byId = router.routesById as unknown as Record<string, { fullPath?: string }>;
    const paths = Object.values(byId).map((route) => route.fullPath);
    expect(paths).toContain("/teams/$teamId");
    expect(paths).toContain("/team-runs/$runId");
  });

  it("gives every detail route a parent for Back, and only System's view is a tab", () => {
    const details = DETAIL_ROUTES.map((detail) => detail.path);
    for (const detail of DETAIL_ROUTES) {
      expect(detail.parent.startsWith("/")).toBe(true);
      expect(detail.parent).not.toBe(detail.path);
      const root = "/" + (detail.parent.split("/")[1] ?? "");
      // The parent sits under a nav path, so Back always lands on a page the nav owns.
      expect(NAV_PATHS).toContain(root);
      // A parent is a nav path itself or a concrete detail pattern, never a dangling guess.
      expect(NAV_PATHS.includes(detail.parent) || detail.parent.includes("$")).toBe(true);
    }
    expect(new Set(details).size).toBe(details.length);
    expect(DETAIL_ROUTES.filter((detail) => detail.tab).map((detail) => detail.path)).toEqual(["/system/$view"]);
  });

  it("builds without throwing and shares no route id between the nav and the detail routes", () => {
    // `createAppRouter` throws "Duplicate routes found with id" when a path is declared twice,
    // as `/operation` once was in both tables.
    expect(() => createAppRouter()).not.toThrow();
    const detailPaths = DETAIL_ROUTES.map((detail) => detail.path);
    expect(detailPaths.filter((path) => NAV_PATHS.includes(path))).toEqual([]);
    expect(new Set(NAV_PATHS).size).toBe(NAV_PATHS.length);
  });

  /**
   * The bench is its own component, and the console is not it.
   *
   * `Bench.test.tsx` builds its own router, so its suite passes whether or not the real tree
   * ever reaches `Bench`. This is the assertion that file cannot make about itself.
   */
  it("sends /teams/$teamId to the bench and /teams to the console", () => {
    const router = createAppRouter();
    const byId = router.routesById as unknown as Record<
      string,
      { options?: { component?: unknown } }
    >;

    expect(byId["/teams/$teamId"]?.options?.component).toBe(Bench);
    expect(byId["/teams"]?.options?.component).toBe(PAGES["/teams"]);
    expect(byId["/teams"]?.options?.component).not.toBe(Bench);
  });

  it("keeps a Bench tab in ?tab= and drops one the Bench does not have", () => {
    const router = createAppRouter();
    const byId = router.routesById as unknown as Record<
      string,
      { options?: { validateSearch?: (search: Record<string, unknown>) => unknown } }
    >;
    const validate = byId["/teams/$teamId"]?.options?.validateSearch;
    if (validate === undefined) throw new Error("/teams/$teamId has no validateSearch");

    for (const tab of ["work", "decisions", "roster", "routines", "charter"]) {
      expect(validate({ tab }), tab).toEqual({ tab });
    }
    expect(validate({ tab: "nope" })).toEqual({});
    expect(validate({ tab: 3 })).toEqual({});
    expect(validate({})).toEqual({});
  });

  /**
   * The two project routes, and the fact that they are two.
   *
   * `Projects.test.tsx` builds a router of its own, so its suite passes whether or not the real
   * tree registers the inspector at all. This is the assertion that file cannot make.
   */
  it("registers the workspace and the inspector as two different routes", () => {
    const router = createAppRouter();
    const byId = router.routesById as unknown as Record<string, { fullPath?: string }>;
    const paths = Object.values(byId).map((route) => route.fullPath);

    expect(paths).toContain("/projects/$projectId/$view");
    expect(paths).toContain("/projects/$projectId/inspect/$view");
  });

  /**
   * The fifth mode, reached by its own segment.
   *
   * `/projects/$projectId/$view` takes any word, and `Workspace` answers an unrecognised mode with
   * `state` rather than a dead end, so a `github` never added to `MODES` would leave the route
   * resolving and the State mode on screen under a URL that says otherwise. Nothing would be red.
   *
   * Asserted through the whole app: the tab strip, the segment and the page have to agree.
   */
  /*
    The mode was "GitHub" until it was renamed "Authority": its subject is what the agent may do
    without asking, and GitHub is one of five sections of that. The old segment is kept here on
    purpose — `Workspace`'s `RENAMED` map is what lets a link somebody kept still land, and this is
    the test that would go red if the map lost it.
  */
  it("draws the Authority mode at the old /projects/$projectId/github", async () => {
    const { router } = await renderApp({ initialPath: "/projects/nucleos/github" });

    expect(router.state.location.pathname).toBe("/projects/nucleos/github");
    // The mode's own sections, which no other mode has — and not the tab, which is on screen
    // whichever mode is open.
    expect(
      await screen.findByRole("region", { name: "GitHub operations without asking" }, { timeout: 10_000 }),
    ).toBeDefined();
    expect(screen.getByRole("region", { name: "What the worktrees may run" })).toBeDefined();
    // State is the fallback an unrecognised segment lands on, so its absence is what proves the
    // segment was recognised.
    expect(screen.queryByRole("region", { name: "Readings" })).toBeNull();
  });

  it("offers the sixth mode in the tab strip, after the five that were there", async () => {
    await renderApp({ initialPath: "/projects/nucleos/state" });

    const modes = await screen.findByRole("navigation", { name: "Project modes" }, { timeout: 10_000 });
    const links = within(modes).getAllByRole("link");

    // Read by position rather than by name because two of the tabs carry a count beside their
    // label once the query behind them has answered.
    expect(links).toHaveLength(6);
    expect(links[4].textContent).toContain("Permissions");
    expect(links[4].getAttribute("href")).toBe("/projects/nucleos/authority");
    expect(links[5].textContent).toContain("Analytics");
    expect(links[5].getAttribute("href")).toBe("/projects/nucleos/analytics");
  });

  it("resolves /analytics with its window, and falls back to 30 for one the núcleo does not serve", async () => {
    const { router } = await renderApp({ initialPath: "/analytics?days=7" });

    expect(await screen.findByRole("heading", { level: 1, name: "Analytics" }, { timeout: 10_000 })).toBeDefined();
    expect((router.state.location.search as { days?: number }).days).toBe(7);
    await waitFor(() =>
      expect(daemon.apiFetch.mock.calls.map(([path]) => String(path))).toContain("/analytics?days=7"),
    );

    daemon.apiFetch.mockClear();
    // The harness types the router narrowly; this is the real one createAppRouter built.
    const app = router as unknown as ReturnType<typeof createAppRouter>;
    await app.navigate({ to: "/analytics", search: { days: 14 } as never });
    await waitFor(() =>
      expect(daemon.apiFetch.mock.calls.map(([path]) => String(path))).toContain("/analytics?days=30"),
    );
  });

  it("opens on Home", async () => {
    await renderApp();

    expect(await screen.findByRole("heading", { level: 1, name: "Home" })).toBeDefined();
  });

  describe("the quick-capture window", () => {
    afterEach(() => {
      window.history.replaceState({}, "", "/");
    });

    it("lands on the capture box, with no rail or kill switch, when loaded as ?window=quick-capture", async () => {
      window.history.replaceState({}, "", "/?window=quick-capture");
      // Handed another place, as `main-window.tsx` hands it the remembered one.
      const { router } = await renderApp({ initialPath: "/runs" });

      expect(await screen.findByRole("textbox", { name: "Capture a note" })).toBeDefined();
      expect(router.state.location.pathname).toBe("/quick-capture");
      expect(screen.queryByRole("navigation", { name: "Sections" })).toBeNull();
      expect(screen.queryByRole("button", { name: /kill switch/i })).toBeNull();
    });

    it("never restores /quick-capture as the main window's place", async () => {
      const { router } = await renderApp({ initialPath: "/quick-capture" });

      await waitFor(() => expect(router.state.location.pathname).toBe("/"));
      expect(await screen.findByRole("heading", { level: 1, name: "Home" })).toBeDefined();
      expect(screen.getByRole("navigation", { name: "Sections" })).toBeDefined();
      expect(screen.queryByRole("textbox", { name: "Capture a note" })).toBeNull();
    });

    it("is a route but not a navigation item", () => {
      const router = createAppRouter();
      const byId = router.routesById as unknown as Record<string, { fullPath?: string }>;
      const paths = Object.values(byId).map((route) => route.fullPath);

      expect(paths).toContain("/quick-capture");
      expect(NAV_PATHS).not.toContain("/quick-capture");
      expect(PAGES["/quick-capture"]).toBeUndefined();
    });
  });
});

describe("browser history (the remote build)", () => {
  afterEach(() => window.history.replaceState(null, "", "/"));

  it("opens on the URL's deep link rather than the remembered place, and pushes entries", async () => {
    window.history.replaceState(null, "", "/mail");
    const router = createAppRouter("/runs", { browserHistory: true });
    expect(router.history.location.pathname).toBe("/mail");

    router.history.push("/files");
    router.history.flush();
    expect(window.location.pathname).toBe("/files");
    expect(router.history.canGoBack()).toBe(true);
    router.history.destroy();
  });

  it("reopens the remembered place from a bare launch", () => {
    window.history.replaceState(null, "", "/");
    const router = createAppRouter("/runs", { browserHistory: true });
    expect(window.location.pathname).toBe("/runs");
    router.history.destroy();
  });
});
