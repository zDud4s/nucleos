// §spec diagramas-vivos D1: the layers, the address that names them, and the ways up.
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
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
// The tree map has its own tests; here only what the surface does with it.
vi.mock("../diagrams/capacity/Capacity", () => ({ Capacity: () => <span>queues</span> }));
vi.mock("../diagrams/tree/TreeDiagram", () => ({
  TreeDiagram: ({ treeId }: { treeId: string }) => <div>map of {treeId}</div>,
}));

afterEach(cleanup);

const open = (initialPath = "/operation") => renderWithRouter(<Operation />, { initialPath });
type Router = Awaited<ReturnType<typeof open>>["router"];
const atSearch = (router: Router, search: object) =>
  waitFor(() => expect(router.state.location.search).toEqual(search));
// The explorer repeats the circle names, so the scene's circle is found by its data attribute.
const circle = async (container: HTMLElement, id: string) => {
  await waitFor(() => expect(container.querySelector(`[data-node="${id}"]`)).not.toBeNull());
  return container.querySelector(`[data-node="${id}"]`) as Element;
};

describe("Operation layers", () => {
  it("goes down by clicking, and each layer is in the address", async () => {
    const { router, container } = await open();
    fireEvent.click(await circle(container, "build"));
    await atSearch(router, { layer: "trees" });
    fireEvent.click(await screen.findByRole("button", { name: /First tree/ }));
    await atSearch(router, { tree: "t1" });
    expect(await screen.findByText("map of t1")).toBeTruthy();
  });

  it("opens a layer straight from its address and follows browser back", async () => {
    const { router, container } = await open();
    fireEvent.click(await circle(container, "build"));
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

  it("shows the five stage circles and the Machine at the root, with the explorer and the pending list", async () => {
    const { container } = await open();
    for (const id of ["inbox", "build", "gate", "queue", "master", "machine"]) await circle(container, id);
    expect(screen.getByRole("navigation", { name: "Explorer" })).toBeTruthy();
    expect(screen.getByTestId("pending-count").textContent).toBe("0");
    expect(screen.queryByRole("region", { name: "capacity" })).toBeNull();
  });

  it("opens a stage circle as its own layer, by click and by zoom", async () => {
    const { router, container } = await open();
    fireEvent.click(await circle(container, "gate"));
    await atSearch(router, { layer: "stage", stage: "gate" });
    expect(await screen.findByTestId("stage-empty")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    await atSearch(router, {});
    fireEvent.wheel(await circle(container, "queue"), { deltaY: -400 });
    await atSearch(router, { layer: "stage", stage: "queue" });
  });

  it("opens the Machine circle as the capacity layer", async () => {
    const { router, container } = await open();
    fireEvent.click(await circle(container, "machine"));
    await atSearch(router, { layer: "machine" });
    expect((await screen.findByRole("region", { name: "capacity" })).textContent).toBe("queues");
    fireEvent.keyDown(window, { key: "Escape" });
    await atSearch(router, {});
  });

  it("navigates from the explorer", async () => {
    const { router } = await open();
    const explorer = await screen.findByRole("navigation", { name: "Explorer" });
    fireEvent.click(within(explorer).getByRole("button", { name: "Master" }));
    await atSearch(router, { layer: "stage", stage: "master" });
    fireEvent.click(within(await screen.findByRole("navigation", { name: "Explorer" })).getByRole("button", { name: "nucleos" }));
    await atSearch(router, {});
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
    expect(layerAbove({ layer: "stage", stage: "gate" })).toEqual({});
    expect(layerAbove({ layer: "machine" })).toEqual({});
  });

  it("keeps the stage and machine layers", () => {
    expect(validateOperationSearch({ layer: "stage", stage: "gate" })).toEqual({ layer: "stage", stage: "gate" });
    expect(validateOperationSearch({ layer: "stage", stage: "" })).toEqual({});
    expect(validateOperationSearch({ layer: "machine", stage: "gate" })).toEqual({ layer: "machine" });
  });
});
