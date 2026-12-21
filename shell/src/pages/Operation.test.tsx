// §spec diagramas-vivos D1: the room's layers, the address that names them, and the ways up.
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { renderWithRouter } from "../test/harness";
import { Operation } from "./Operation";
import { layerAbove, validateOperationSearch } from "./operationSearch";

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
  useOpsSnapshot: () => ({ snapshot: null }),
}));

afterEach(cleanup);

const open = (initialPath = "/operation") => renderWithRouter(<Operation />, { initialPath });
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
