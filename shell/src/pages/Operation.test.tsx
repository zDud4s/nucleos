// §spec diagramas-vivos D1: the room's layers, the address that names them, and the ways up.
import { act, cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { renderWithRouter } from "../test/harness";
import { Operation } from "./Operation";
import { isLiving, layerAbove, validateOperationSearch } from "./operationSearch";
import type { LivingViewProps } from "../diagrams/living/view";

const living = vi.hoisted(() => ({
  feed: vi.fn(() => ({ now: 0, age: null, down: false, sources: {} })),
  snapshot: vi.fn(() => ({ snapshot: null })),
  props: null as unknown,
}));
vi.mock("../diagrams/living/data", () => ({ useLivingFeed: living.feed }));
// The view draws on a canvas and has its own tests; here only what the page hands it and hears back.
vi.mock("../diagrams/living/view", () => ({
  LivingView: (props: LivingViewProps) => {
    living.props = props;
    return <div data-testid="living" />;
  },
}));

vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  apiFetch: async (path: string) => {
    if (path === "/journal/trees") {
      return {
        trees: [
          {
            id: "t1",
            title: "First tree",
            state: "running",
            created_at: "2026-12-16T10:00:00Z",
            waiting: null,
            cost: { runs: 0, usd: 0, unmeasured_runs: 0 },
            branches: [],
          },
        ],
      };
    }
    throw new Error(`unexpected ${path}`);
  },
}));
vi.mock("../data/system", () => ({ useProjects: () => ({ data: [{ project_id: "other" }, { project_id: "nucleos" }] }) }));
vi.mock("../diagrams/common/useOps", () => ({
  useOpsLive: () => ({ snapshot: null, recent: [], store: undefined, seq: 0 }),
  useOpsSnapshot: living.snapshot,
}));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const open = (initialPath = "/operation?layer=room") => renderWithRouter(<Operation />, { initialPath });
type Router = Awaited<ReturnType<typeof open>>["router"];
const atSearch = (router: Router, search: object) =>
  waitFor(() => expect(router.state.location.search).toEqual(search));
// The explorer repeats the circle names, so a scene's node is found by the engine's key.
const node = async (container: HTMLElement, key: string) => {
  await waitFor(() => expect(container.querySelector(`g[data-key="${key}"]`)).not.toBeNull());
  return container.querySelector(`g[data-key="${key}"]`) as Element;
};
const explorer = () => screen.findByRole("navigation", { name: "Explorer" });

describe("Operation room", () => {
  it("shows the stage circles and the Machine at the root, with the explorer and the waiting badge", async () => {
    const { container } = await open();
    for (const key of ["inbox", "build", "gate", "queue", "master", "machine"]) await node(container, `st-${key}`);
    expect(await explorer()).toBeTruthy();
    expect(container.querySelector(".wbtn .badge")?.textContent).toBe("0");
  });

  it("opens one side pane at a time over the canvas, for a narrow window", async () => {
    const { container } = await open();
    await explorer();
    const room = container.querySelector(".room") as HTMLElement;
    fireEvent.click(screen.getByRole("button", { name: "Explorer" }));
    expect(room.classList.contains("show-ex")).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Details" }));
    expect(room.classList.contains("show-dt")).toBe(true);
    expect(room.classList.contains("show-ex")).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Details" }));
    expect(room.classList.contains("show-dt")).toBe(false);
  });

  it("goes down by clicking, and each layer is in the address", async () => {
    const { router, container } = await open();
    fireEvent.click(await node(container, "st-build"));
    await atSearch(router, { layer: "trees" });
    fireEvent.click(await node(container, "it-t1"));
    await atSearch(router, { tree: "t1" });
  });

  it("opens a stage circle as its own layer, and Escape goes back up", async () => {
    const { router, container } = await open();
    fireEvent.click(await node(container, "st-gate"));
    await atSearch(router, { layer: "stage", stage: "gate" });
    fireEvent.keyDown(window, { key: "Escape" });
    await atSearch(router, {});
  });

  it("opens the Machine circle as the machine layer", async () => {
    const { router, container } = await open();
    fireEvent.click(await node(container, "st-machine"));
    await atSearch(router, { layer: "machine" });
    expect(await screen.findByText("Machine", { selector: ".crumbs a" })).toBeTruthy();
  });

  it("names the layer in the breadcrumb and goes up from it", async () => {
    const { router } = await open("/operation?tree=t1");
    const crumbs = await waitFor(() => {
      const el = document.querySelector(".crumbs");
      expect(el?.textContent).toContain("First tree");
      return el as HTMLElement;
    });
    expect(crumbs.textContent).toContain("Build");
    fireEvent.click(within(crumbs).getByText("Build"));
    await atSearch(router, { layer: "trees" });
  });

  it("navigates from the explorer", async () => {
    const { router } = await open();
    fireEvent.click(within(await explorer()).getByText("Master"));
    await atSearch(router, { layer: "stage", stage: "master" });
    fireEvent.click(within(await explorer()).getByText("nucleos"));
    await atSearch(router, {});
  });

  it("pauses and resumes the live view", async () => {
    await open();
    fireEvent.click(await screen.findByRole("button", { name: "Pause" }));
    expect(await screen.findByRole("button", { name: "Resume" })).toBeTruthy();
  });
});

describe("Operation living logo", () => {
  const props = () => living.props as LivingViewProps;
  const bare = { project: undefined, tree: undefined, branch: undefined, range: undefined, page: undefined };
  const go = (route: LivingViewProps["route"], options?: { replace?: boolean }) =>
    act(() => props().onRoute(route, options));
  // The page hands the view what the address says.
  const shows = (route: LivingViewProps["route"]) => waitFor(() => expect(props().route).toEqual({ ...bare, ...route }));

  it("is the bare address, without the room around it or the room's reads", async () => {
    const { container } = await open("/operation");
    expect(await screen.findByTestId("living")).toBeTruthy();
    expect(props().route).toEqual(bare);
    expect(props().feed).toEqual({ now: 0, age: null, down: false, sources: {} });
    expect(container.querySelector(".room")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(living.snapshot).not.toHaveBeenCalled();
  });

  it("leaves the living feed unread while the room is shown", async () => {
    const { container } = await open();
    await node(container, "st-build");
    expect(screen.queryByTestId("living")).toBeNull();
    expect(living.feed).not.toHaveBeenCalled();
  });

  it("puts the zoom in the address, so back and forward walk it", async () => {
    const { router } = await open("/operation");
    await screen.findByTestId("living");
    go({ project: "p" });
    await atSearch(router, { focus: "p" });
    go({ project: "p", tree: "t1" });
    await atSearch(router, { focus: "p", ring: "t1" });
    go({ project: "p", tree: "t1", branch: "a" });
    await atSearch(router, { focus: "p", ring: "t1", lane: "a" });
    await shows({ project: "p", tree: "t1", branch: "a" });
    act(() => router.history.back());
    await atSearch(router, { focus: "p", ring: "t1" });
    await shows({ project: "p", tree: "t1" });
    act(() => router.history.forward());
    await atSearch(router, { focus: "p", ring: "t1", lane: "a" });
    go({});
    await atSearch(router, {});
    await shows({});
  });

  it("brings every route the view emits back from the address, ids that look like numbers included", async () => {
    const { router } = await open("/operation");
    await screen.findByTestId("living");
    const routes: LivingViewProps["route"][] = [
      { project: "7" },
      { project: "007", range: "3d" },
      { project: "p", range: "all" },
      { project: "p", page: 1 },
      { project: "p", range: "3d", page: 2 },
      { project: "true", tree: "42" },
      { project: "p", tree: "1e3", range: "all", page: 1 },
      { project: "p", tree: "t1", branch: "root", range: "3d" },
      { project: "p", tree: "t1", branch: "12", page: 1 },
    ];
    for (const route of routes) {
      go(route);
      await shows(route);
    }
    for (const route of routes.slice(0, -1).reverse()) {
      act(() => router.history.back());
      await shows(route);
    }
    act(() => router.history.forward());
    await shows(routes[1]);
  });

  it("opens a typed address on the level it names", async () => {
    await open("/operation?focus=p&ring=42&lane=a&span=3d&fold=1");
    await screen.findByTestId("living");
    await shows({ project: "p", tree: "42", branch: "a", range: "3d", page: 1 });
  });

  it("replaces the address when the view asks for it", async () => {
    const { router } = await open("/operation");
    await screen.findByTestId("living");
    go({ project: "p" });
    await atSearch(router, { focus: "p" });
    go({ project: "p", tree: "t1" }, { replace: true });
    await atSearch(router, { focus: "p", ring: "t1" });
    act(() => router.history.back());
    await atSearch(router, {});
  });

  it("goes home from the room's root", async () => {
    const { router, container } = await open();
    await node(container, "st-build");
    fireEvent.click(within(await explorer()).getByText("nucleos"));
    await atSearch(router, {});
    expect(await screen.findByTestId("living")).toBeTruthy();
  });
});

describe("Operation address", () => {
  it("shows the living logo only when nothing names the room", () => {
    for (const search of [{}, { focus: "p" }, { focus: "p", ring: "t1", lane: "a", span: "all", fold: 1 }]) {
      expect(isLiving(validateOperationSearch(search))).toBe(true);
    }
    for (const search of [
      { layer: "room" },
      { layer: "trees" },
      { layer: "agents" },
      { layer: "machine" },
      { layer: "stage", stage: "gate" },
      { stage: "gate" },
      { tree: "t1" },
      { branch: "a" },
      { project: "nucleos" },
      { node: "a" },
      { job: 7 },
    ]) {
      expect(isLiving(validateOperationSearch(search)), JSON.stringify(search)).toBe(false);
    }
  });

  it("keeps the living logo's zoom, and drops it beside the room's params", () => {
    expect(validateOperationSearch({ focus: 7, ring: 42, lane: "a" })).toEqual({ focus: "7", ring: "42", lane: "a" });
    expect(validateOperationSearch({ focus: "p", span: "3d", fold: "2" })).toEqual({ focus: "p", span: "3d", fold: 2 });
    expect(validateOperationSearch({ focus: "p", ring: "t1", tree: "t2" })).toEqual({ tree: "t2" });
    expect(validateOperationSearch({ focus: "p", job: 7 })).toEqual({ job: 7 });
    expect(layerAbove({ layer: "room" })).toEqual({});
  });

  it("drops what the living logo cannot show", () => {
    // Nothing without a project, no branch without its tree.
    expect(validateOperationSearch({ ring: "t1", lane: "a", span: "all", fold: 1 })).toEqual({});
    expect(validateOperationSearch({ focus: "", ring: "t1" })).toEqual({});
    expect(validateOperationSearch({ focus: "p", lane: "a" })).toEqual({ focus: "p" });
    for (const nonsense of [{ span: "24h" }, { span: 3 }, { fold: 0 }, { fold: -1 }, { fold: 1.5 }, { fold: "x" }]) {
      expect(validateOperationSearch({ focus: "p", ...nonsense }), JSON.stringify(nonsense)).toEqual({ focus: "p" });
    }
  });

  it("keeps only what names a layer", () => {
    expect(validateOperationSearch({ tree: 42, layer: "trees" })).toEqual({ tree: "42" });
    expect(validateOperationSearch({ layer: "other", tree: "" })).toEqual({});
  });

  it("knows the layer above", () => {
    expect(layerAbove({ tree: "t1" })).toEqual({ layer: "trees" });
    expect(layerAbove({ layer: "trees" })).toEqual({});
    expect(layerAbove({})).toBeNull();
    expect(layerAbove({ layer: "stage", stage: "gate" })).toEqual({});
    expect(layerAbove({ layer: "machine" })).toEqual({});
  });

  it("keeps the stage and machine layers", () => {
    expect(validateOperationSearch({ layer: "stage", stage: "gate" })).toEqual({ layer: "stage", stage: "gate" });
    expect(validateOperationSearch({ layer: "stage", stage: "" })).toEqual({});
    expect(validateOperationSearch({ layer: "machine", stage: "gate" })).toEqual({ layer: "machine" });
  });
});
