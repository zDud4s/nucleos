// §spec diagramas-vivos D1: the layers, the address that names them, and the ways up.
import { cleanup, fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { JourneyStripProps } from "../diagrams/journey/JourneyStrip";
import { renderWithRouter } from "../test/harness";
import { CapacitySlot, Operation } from "./Operation";
import { layerAbove, validateOperationSearch } from "./operationSearch";

vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  apiFetch: async () => ({
    trees: [
      {
        id: "t1",
        title: "First tree",
        state: "running",
        waiting: null,
        cost: { runs: 0, usd: 0, unmeasured_runs: 0 },
        branches: [],
      },
    ],
  }),
}));
vi.mock("../data/system", () => ({ useProjects: () => ({ data: [{ project_id: "other" }, { project_id: "nucleos" }] }) }));
vi.mock("../diagrams/common/useOps", () => ({
  useOpsLive: () => ({ snapshot: null, recent: [], store: undefined, seq: 0 }),
  useOpsSnapshot: () => ({ snapshot: null }),
}));
// The strip and the tree map have their own tests; here only what the surface does with them.
vi.mock("../diagrams/journey/JourneyStrip", () => ({
  JourneyStrip: ({ onSelectStage, onOpenAwaiting }: JourneyStripProps) => (
    <>
      <button type="button" onClick={() => onSelectStage?.("work")}>work</button>
      <button type="button" onClick={() => onSelectStage?.("gate")}>gate</button>
      <button type="button" onClick={onOpenAwaiting}>awaiting</button>
    </>
  ),
}));
vi.mock("../diagrams/capacity/Capacity", () => ({ Capacity: () => <span>queues</span> }));
vi.mock("../diagrams/tree/TreeDiagram", () => ({
  TreeDiagram: ({ treeId }: { treeId: string }) => <div>map of {treeId}</div>,
}));

afterEach(cleanup);

const open = (initialPath = "/operation") => renderWithRouter(<Operation />, { initialPath });
type Router = Awaited<ReturnType<typeof open>>["router"];
const atSearch = (router: Router, search: object) =>
  waitFor(() => expect(router.state.location.search).toEqual(search));

describe("Operation layers", () => {
  it("goes down by clicking, and each layer is in the address", async () => {
    const { router } = await open();
    fireEvent.click(await screen.findByRole("button", { name: "work" }));
    await atSearch(router, { layer: "trees" });
    fireEvent.click(await screen.findByRole("button", { name: /First tree/ }));
    await atSearch(router, { tree: "t1" });
    expect(await screen.findByText("map of t1")).toBeTruthy();
  });

  it("opens a layer straight from its address and follows browser back", async () => {
    const { router } = await open();
    fireEvent.click(await screen.findByRole("button", { name: "work" }));
    fireEvent.click(await screen.findByRole("button", { name: /First tree/ }));
    await screen.findByText("map of t1");
    // The harness types only `state`; the router behind it is the real one.
    (router as unknown as { history: { back: () => void } }).history.back();
    await atSearch(router, { layer: "trees" });
    expect(await screen.findByRole("list", { name: "Trees" })).toBeTruthy();
  });

  it.each(["Escape", "Backspace"])("goes up one layer on %s", async (key) => {
    const { router } = await open("/operation?tree=t1");
    await screen.findByText("map of t1");
    fireEvent.keyDown(window, { key });
    await atSearch(router, { layer: "trees" });
    await screen.findByRole("list", { name: "Trees" });
    fireEvent.keyDown(window, { key });
    await atSearch(router, {});
  });

  it("goes up on a double-click on empty space, not on a node", async () => {
    const { router, container } = await open("/operation?layer=trees");
    const node = await screen.findByRole("button", { name: /First tree/ });
    fireEvent.doubleClick(node);
    expect(router.state.location.search).toEqual({ layer: "trees" });
    fireEvent.doubleClick(container.querySelector("[data-zoom-surface]") as Element);
    await atSearch(router, {});
  });

  it("enters the node under the cursor on zoom in, and leaves on zoom out", async () => {
    const { router } = await open("/operation?layer=trees");
    fireEvent.wheel(await screen.findByRole("button", { name: /First tree/ }), { deltaY: -400 });
    await atSearch(router, { tree: "t1" });
    await new Promise((resolve) => setTimeout(resolve, 300));
    fireEvent.wheel(await screen.findByText("map of t1"), { deltaY: 400 });
    await atSearch(router, { layer: "trees" });
  });

  it("leads to the states of a stage with nothing beneath, and to Waiting from the awaiting circle", async () => {
    const { router } = await open();
    fireEvent.click(await screen.findByRole("button", { name: "gate" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/projects/nucleos/map"));
    expect(router.state.location.search).toEqual({ view: "states", entity: "verify" });
    fireEvent.click(screen.getByRole("button", { name: "awaiting" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/waiting"));
  });

  it("mounts the queues in the capacity slot, on the system layer", async () => {
    await open();
    expect((await screen.findByRole("region", { name: "capacity" })).textContent).toBe("queues");
  });

  it("holds a capacity slot another view can fill", async () => {
    await renderWithRouter(
      <CapacitySlot>
        <span>here</span>
      </CapacitySlot>,
    );
    expect((await screen.findByRole("region", { name: "capacity" })).textContent).toBe("here");
  });
});

describe("Operation address", () => {
  it("keeps only what names a layer", () => {
    expect(validateOperationSearch({ tree: 42, layer: "trees" })).toEqual({ tree: "42" });
    expect(validateOperationSearch({ layer: "other", tree: "" })).toEqual({});
  });

  it("knows the layer above", () => {
    expect(layerAbove({ tree: "t1" })).toEqual({ layer: "trees" });
    expect(layerAbove({ layer: "trees" })).toEqual({});
    expect(layerAbove({})).toBeNull();
  });
});
