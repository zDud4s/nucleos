import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { ApiRefusal } from "../data/client";
import { renderWithQuery } from "../test/harness";
import { CentralProjects } from "./CentralProjects";

const answer = (over: Record<string, unknown> = {}) => ({
  projects: [
    {
      project_uid: "u1",
      slug: "alpha",
      remote: null,
      machines: [
        { machine_id: "m1", name: "laptop" },
        { machine_id: "m2", name: "desk" },
      ],
      holder: { machine_id: "m2", epoch: 3 },
    },
    {
      project_uid: "u2",
      slug: "bravo",
      remote: null,
      machines: [{ machine_id: "m1", name: "laptop" }],
      holder: { machine_id: "m1", epoch: 1 },
    },
  ],
  synced_at: "2026-11-21T10:00:00Z",
  pending: 3,
  outdated: false,
  ...over,
});

describe("CentralProjects", () => {
  it("lists_each_project_once_with_one_label_per_machine", async () => {
    daemon.apiFetch.mockResolvedValue(answer());
    renderWithQuery(<CentralProjects />);
    expect(await screen.findAllByText("alpha")).toHaveLength(1);
    expect(screen.getAllByText("bravo")).toHaveLength(1);
    expect(screen.getAllByText("laptop")).toHaveLength(2);
    expect(screen.getAllByText("desk")).toHaveLength(1);
  });

  it("shows_no_prose_only_labels_and_the_sync_time_in_a_tip", async () => {
    daemon.apiFetch.mockResolvedValue(answer());
    renderWithQuery(<CentralProjects />);
    await screen.findByText("alpha");
    expect(screen.queryByText(/pending/)).toBeNull();
    fireEvent.focus(screen.getByRole("button", { name: "Sync state" }));
    expect(await screen.findByText(/3 pending/)).toBeTruthy();
    expect(screen.getByText(/Synced/)).toBeTruthy();
  });

  it("renders_nothing_for_a_node_that_never_joined", async () => {
    daemon.apiFetch.mockResolvedValue(answer({ projects: [], synced_at: null, pending: 0 }));
    const { container } = renderWithQuery(<CentralProjects />);
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalled());
    expect(container.textContent).toBe("");
  });

  it("an_outdated_node_shows_a_label_and_the_reason_in_a_keyboard_reachable_tip", async () => {
    daemon.apiFetch.mockResolvedValue(answer({ outdated: true, outdated_reason: "protocol 1 is outside 2..=3" }));
    renderWithQuery(<CentralProjects />);
    const label = await screen.findByText("Outdated");
    expect(label.getAttribute("title")).toBeNull();
    act(() => label.parentElement!.focus());
    expect(await screen.findByText("protocol 1 is outside 2..=3")).toBeTruthy();
  });

  it("keeps_the_last_list_while_a_refetch_fails", async () => {
    daemon.apiFetch.mockResolvedValueOnce(answer());
    const { queryClient } = renderWithQuery(<CentralProjects />);
    await screen.findByText("alpha");
    daemon.apiFetch.mockRejectedValue(new Error("down"));
    await queryClient.refetchQueries({ queryKey: ["central", "projects"] });
    expect(screen.getByText("alpha")).toBeTruthy();
  });

  it("the_projects_list_marks_the_holder_and_offers_take_on_the_others", async () => {
    // This machine is m1: it holds bravo, and alpha is held by m2.
    daemon.apiFetch.mockImplementation(async (path: string) =>
      path === "/central/machines"
        ? { machines: [{ machine_id: "m1", name: "laptop" }, { machine_id: "m2", name: "desk" }] }
        : path.endsWith("/take")
          ? { epoch: 4 }
          : answer(),
    );
    renderWithQuery(<CentralProjects />);
    await screen.findByText("alpha");
    const holders = await screen.findAllByTitle("Holder");
    expect(holders.map((node) => node.textContent)).toEqual(["desk", "laptop"]);
    const takes = await screen.findAllByRole("button", { name: "Take" });
    expect(takes).toHaveLength(1);
    fireEvent.click(takes[0]);
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/central/projects/u1/take",
        { method: "POST", body: "{}" },
      ),
    );
  });

  const serveTake = (take: () => unknown) =>
    daemon.apiFetch.mockImplementation(async (path: string) => {
      if (path === "/central/machines") {
        return { machines: [{ machine_id: "m1", name: "laptop" }, { machine_id: "m2", name: "desk" }] };
      }
      if (path.endsWith("/take")) {
        const out = take();
        if (out instanceof Error) throw out;
        return out;
      }
      return answer();
    });

  it("a_refused_take_shows_a_short_label_with_the_detail_in_a_title", async () => {
    serveTake(() => new ApiRefusal(409, "slug_taken", "slug_taken detail"));
    renderWithQuery(<CentralProjects />);
    fireEvent.click(await screen.findByRole("button", { name: "Take" }));
    const label = await screen.findByText("Take refused");
    expect(label.getAttribute("title")).toBe("slug_taken detail");
  });

  it("a_successful_take_shows_no_refusal", async () => {
    serveTake(() => ({ epoch: 4 }));
    renderWithQuery(<CentralProjects />);
    fireEvent.click(await screen.findByRole("button", { name: "Take" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/central/projects/u1/take", { method: "POST", body: "{}" }),
    );
    expect(screen.queryByText(/Take refused|Take failed|Holder changed/)).toBeNull();
  });
});
