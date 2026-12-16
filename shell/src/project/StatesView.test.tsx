import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));
vi.mock("../lib/vscode", () => ({
  openInVscode: vi.fn(() => Promise.resolve()),
  editorRemoteNote: () => null,
}));

import { StatesView } from "./StatesView";
import { ModeMap } from "./ModeMap";
import { createAppQueryClient } from "../app/queryClient";
import { openInVscode } from "../lib/vscode";
import type { ProjectStates } from "../data/project-states";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  vi.mocked(openInVscode).mockClear();
});

const ANSWER: ProjectStates = {
  root: "C:/p",
  files_read: 12,
  machines: [
    {
      table: "vcs_requests",
      column: "status",
      states: ["queued", "running"],
      transitions: [
        {
          from: "queued",
          to: "running",
          function: "claim_next",
          path: "core/src/execution/vcs/queue.rs",
          line: 356,
        },
      ],
    },
  ],
};

function withClient(ui: React.ReactElement) {
  return render(<QueryClientProvider client={createAppQueryClient()}>{ui}</QueryClientProvider>);
}

describe("the States view", () => {
  it("draws one titled graph per machine with the function on its edge", async () => {
    daemon.apiFetch.mockResolvedValue(ANSWER);
    withClient(<StatesView projectId="alpha" />);
    expect(await screen.findByRole("heading", { name: "vcs_requests.status" })).toBeTruthy();
    expect(screen.getByRole("region", { name: "vcs_requests.status" })).toBeTruthy();
    expect(screen.getByRole("img")).toBeTruthy();
    expect(screen.getAllByText(/claim_next/).length).toBeGreaterThan(0);
  });

  it("draws circles and octilinear links, with no arrow heads", async () => {
    daemon.apiFetch.mockResolvedValue(ANSWER);
    const { container } = withClient(<StatesView projectId="alpha" />);
    await screen.findByRole("img");
    expect(container.querySelector("marker, rect, line, title, [marker-end]")).toBeNull();
    expect(container.querySelectorAll("[data-state] circle").length).toBe(2);
  });

  it("opens VS Code at the transition's file and line", async () => {
    daemon.apiFetch.mockResolvedValue(ANSWER);
    withClient(<StatesView projectId="alpha" />);
    fireEvent.click(
      await screen.findByRole("button", { name: "core/src/execution/vcs/queue.rs:356" }),
    );
    await waitFor(() =>
      expect(openInVscode).toHaveBeenCalledWith("C:/p/core/src/execution/vcs/queue.rs", 356),
    );
  });

  it("says so when the project has no state machine", async () => {
    daemon.apiFetch.mockResolvedValue({ root: "C:/p", files_read: 3, machines: [] });
    withClient(<StatesView projectId="alpha" />);
    expect(await screen.findByText(/No state machines/)).toBeTruthy();
  });

  it("says an entity has no state machine and still draws the others", async () => {
    daemon.apiFetch.mockResolvedValue(ANSWER);
    withClient(<StatesView projectId="alpha" entity="task_claims" />);
    expect(await screen.findByText("No state machine for task_claims")).toBeTruthy();
    expect(screen.getByRole("region", { name: "vcs_requests.status" })).toBeTruthy();
  });

  describe("live layer", () => {
    const LIVE = {
      hours: 24,
      seq: 9,
      entities: [
        {
          kind: "vcs_request",
          tables: ["vcs_requests"],
          observed: ["queued"],
          counts: [{ state: "queued", count: 3 }],
          edges: [{ from: "queued", to: "running", count: 7 }],
          instances: [{ id: "10", state: "queued", age_s: 7200, cause: "admit" }],
        },
      ],
    };
    const STEPS = [
      { seq: 1, at: "2026-12-15T10:00:00+00:00", from: null, to: "queued", cause: "admit", run_id: null },
    ];

    function serve() {
      daemon.apiFetch.mockImplementation((path: string) => {
        if (path.includes("/map/states/live")) return Promise.resolve(LIVE);
        if (path.includes("/map/states/path")) return Promise.resolve(STEPS);
        return Promise.resolve(ANSWER);
      });
    }

    it("shows the count in the state and thickens the edge by recent transitions", async () => {
      serve();
      const { container } = withClient(<StatesView projectId="alpha" />);
      expect(await screen.findByText("queued · 3")).toBeTruthy();
      const edge = container.querySelector('[data-edge="queued->running"]');
      expect(edge?.getAttribute("data-weight")).toBe("7");
      const line = edge?.querySelector("path");
      expect(Number(line?.getAttribute("stroke-width"))).toBeGreaterThan(1);
    });

    it("keeps a never-observed state, grey and labelled", async () => {
      serve();
      const { container } = withClient(<StatesView projectId="alpha" />);
      expect((await screen.findAllByText("nunca observado")).length).toBeGreaterThan(0);
      const node = container.querySelector('[data-state="running"]');
      expect(node?.getAttribute("data-never")).toBe("true");
      expect(container.querySelector('[data-state="queued"]')?.getAttribute("data-never")).toBeNull();
    });

    it("lists each instance with its age and cause, and draws the path of the clicked one", async () => {
      serve();
      const { container } = withClient(<StatesView projectId="alpha" />);
      const button = await screen.findByRole("button", { name: "vcs_request 10" });
      expect(screen.getByText(/queued · 2 h · admit/)).toBeTruthy();
      fireEvent.click(button);
      expect(await screen.findByRole("list", { name: "Path of 10" })).toBeTruthy();
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/projects/alpha/map/states/path?kind=vcs_request&id=10",
      );
      const circle = container.querySelector('[data-state="queued"] circle');
      expect(circle?.getAttribute("stroke")).toBe("#4fd1e0");
    });
  });

  it("opens from the map's States door even while the map is unanswered", async () => {
    daemon.apiFetch.mockImplementation((path: string) => {
      if (path === "/projects/alpha/map/states") return Promise.resolve(ANSWER);
      if (path === "/projects/alpha/map") return new Promise(() => {});
      return Promise.resolve([]);
    });
    withClient(<ModeMap projectId="alpha" />);
    fireEvent.click(await screen.findByRole("button", { name: /^States/ }));
    expect(await screen.findByRole("heading", { name: "vcs_requests.status" })).toBeTruthy();
    expect(daemon.apiFetch).toHaveBeenCalledWith("/projects/alpha/map/states");
  });
});
