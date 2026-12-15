import { fireEvent, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { apiFetch } from "../../data/client";
import type { Tree } from "../../data/trees";
import { renderWithRouter } from "../../test/harness";
import { TreeDiagram } from "./TreeDiagram";

vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  apiFetch: vi.fn(),
}));

const tree: Tree = {
  id: "t1",
  title: "Tree one",
  has_title: true,
  purpose: null,
  state: "open",
  created_at: "2026-12-15T10:00:00Z",
  waiting: null,
  cost: { runs: 3, usd: 1.2, unmeasured_runs: 0 },
  branches: [],
};

const detail = {
  id: "t1",
  root_node_id: "n-root",
  project_id: "p",
  feature_branch: "spec/x",
  state: "open",
  manifest: {
    branches: {
      root: { name: "root", state: "building", node_id: "n-root" },
      api: { name: "api", state: "parked", node_id: "n-api", park: { decision_id: "d1", question: "Which port?" } },
    },
  },
};

const silent = () => new Promise<ReadableStream<Uint8Array>>(() => undefined);

beforeEach(() => {
  vi.stubGlobal(
    "DOMMatrixReadOnly",
    class {
      m22 = 1;
    },
  );
  vi.mocked(apiFetch).mockReset();
  vi.mocked(apiFetch).mockImplementation(async (path: string) => {
    if (path === "/trees/t1") return detail;
    if (path.startsWith("/nodes/tree/n-root")) return { nodes: [] };
    if (path === "/projects/p/map/states") return { root: "", files_read: 0, machines: [] };
    return {};
  });
});

describe("TreeDiagram", () => {
  it("draws the branches and opens on the one that asks", async () => {
    renderWithRouter(<TreeDiagram tree={tree} openOps={silent} />);
    expect(await screen.findByRole("button", { name: "api: parked" })).toHaveAttribute("data-hue", "waiting");
    expect(screen.getByRole("button", { name: "root: building" })).toHaveAttribute("data-hue", "running");
    expect(screen.getByText("Needs your decision")).toBeInTheDocument();
    expect(screen.getByText("Which port?")).toBeInTheDocument();
    expect(await screen.findByText(/no branch state machine/)).toBeInTheDocument();
  });

  it("sends the answer inline", async () => {
    renderWithRouter(<TreeDiagram tree={tree} openOps={silent} />);
    fireEvent.change(await screen.findByRole("textbox", { name: "Your answer" }), { target: { value: "8080" } });
    fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
    await waitFor(() =>
      expect(
        vi.mocked(apiFetch).mock.calls.some(([path, init]) => path.includes("d1") && String(init?.body).includes("8080")),
      ).toBe(true),
    );
  });

  it("shows the picked node in the panel", async () => {
    renderWithRouter(<TreeDiagram tree={tree} openOps={silent} />);
    fireEvent.click(await screen.findByRole("button", { name: "root: building" }));
    expect(screen.getByRole("region", { name: "Branch root" })).toBeInTheDocument();
  });
});
