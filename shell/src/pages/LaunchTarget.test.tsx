import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));
const shell = vi.hoisted(() => ({ machines: [] as unknown[] }));
vi.mock("../data/machines", async (original) => ({
  ...(await original<typeof import("../data/machines")>()),
  useMachines: () => shell.machines,
}));

import { ApiRefusal } from "../data/client";
import type { CentralProject } from "../data/central";
import { renderWithQuery } from "../test/harness";
import { LaunchTarget } from "./LaunchTarget";

const HERE = { id: "here", name: "This machine", reachable: true, needsPairing: false };
const tower = (over: Record<string, unknown> = {}) => ({
  id: "tower",
  name: "Tower",
  reachable: true,
  needsPairing: false,
  machine_id: "m2",
  ...over,
});

const project = (over: Partial<CentralProject> = {}): CentralProject => ({
  project_uid: "u1",
  slug: "alpha",
  remote: "git@host:team/app.git",
  machines: [
    { machine_id: "m1", name: "laptop" },
    { machine_id: "m2", name: "desk" },
  ],
  holder: { machine_id: "m2", epoch: 3 },
  ...over,
});

// This machine is m1, the first of `/central/machines`; the tower is m2.
function serve(parent: string | null = "C:/home/NucleOS/Projects", take: () => unknown = () => ({ epoch: 4 })) {
  daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
    if (path === "/central/machines") {
      return {
        machines: [
          { machine_id: "m1", name: "laptop" },
          { machine_id: "m2", name: "desk" },
        ],
      };
    }
    if (path === "/central/clone-default") return { parent_dir: parent };
    if (path.endsWith("/take")) {
      const answer = take();
      if (answer instanceof Error) throw answer;
      return answer;
    }
    if (path === "/runs" && init?.method === "POST") return { id: 7 };
    return [];
  });
}

const posts = (suffix: string) =>
  daemon.apiFetch.mock.calls.filter(([path]) => typeof path === "string" && path.endsWith(suffix));

const withoutLaptop = () => project({ machines: [{ machine_id: "m2", name: "desk" }] });

beforeEach(() => {
  daemon.apiFetch.mockReset();
  shell.machines = [HERE, tower()];
});

describe("LaunchTarget", () => {
  it("the_picker_defaults_to_the_holder_by_name", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    const select = (await screen.findByLabelText("Launch node")) as HTMLSelectElement;
    await waitFor(() => expect(select.selectedOptions[0].textContent).toBe("desk"));
  });

  it("choosing_another_node_takes_the_project_before_creating_the_run", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    const select = await screen.findByLabelText("Launch node");
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(select, { target: { value: "m1" } });
    fireEvent.click(await screen.findByRole("button", { name: "Launch" }));
    await waitFor(() => expect(posts("/runs")).toHaveLength(1));
    const paths = daemon.apiFetch.mock.calls.map(([path]) => path);
    expect(paths.indexOf("/central/projects/u1/take")).toBeGreaterThan(-1);
    expect(paths.indexOf("/central/projects/u1/take")).toBeLessThan(paths.indexOf("/runs"));
    // Taking on this machine goes to the local daemon: no machine argument.
    expect(posts("/take")[0]).toHaveLength(2);
  });

  it("an_unreachable_target_disables_launch_and_explains_in_a_title", async () => {
    serve();
    shell.machines = [HERE, tower({ reachable: false })];
    renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    const launch = (await screen.findByRole("button", { name: "Launch" })) as HTMLButtonElement;
    await waitFor(() => expect(launch.getAttribute("title")).toBe("Unreachable"));
    expect(launch.disabled).toBe(true);
  });

  it("a_stale_epoch_shows_a_short_label_and_does_not_create_the_run", async () => {
    serve(null, () => new ApiRefusal(409, "stale_epoch", "stale_epoch"));
    renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    const select = await screen.findByLabelText("Launch node");
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(select, { target: { value: "m1" } });
    fireEvent.click(await screen.findByRole("button", { name: "Launch" }));
    expect(await screen.findByText("Holder changed")).toBeTruthy();
    expect(posts("/runs")).toHaveLength(0);
  });

  it("a_stale_epoch_title_names_the_current_holder", async () => {
    serve(null, () => new ApiRefusal(409, "stale_epoch", "", { holder: { machine_id: "m2", epoch: 5 } }));
    renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    const select = await screen.findByLabelText("Launch node");
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(select, { target: { value: "m1" } });
    fireEvent.click(await screen.findByRole("button", { name: "Launch" }));
    expect((await screen.findByText("Holder changed")).getAttribute("title")).toBe("Held by m2");
  });

  it("a_holderless_project_launched_on_another_node_does_not_take", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project({ holder: null })} prompt="go" />);
    const select = await screen.findByLabelText("Launch node");
    await screen.findByRole("option", { name: "desk" });
    fireEvent.change(select, { target: { value: "m2" } });
    fireEvent.click(await screen.findByRole("button", { name: "Launch" }));
    await waitFor(() => expect(posts("/runs")).toHaveLength(1));
    expect(posts("/take")).toHaveLength(0);
  });

  it("a_holderless_project_launched_here_with_a_local_copy_does_not_take", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project({ holder: null })} prompt="go" />);
    await screen.findByRole("option", { name: "This machine" });
    fireEvent.click(await screen.findByRole("button", { name: "Launch" }));
    await waitFor(() => expect(posts("/runs")).toHaveLength(1));
    expect(posts("/take")).toHaveLength(0);
  });

  it("the_picker_shows_no_prose_only_names_and_the_reason_in_a_title", async () => {
    serve();
    shell.machines = [HERE, tower({ reachable: false })];
    const { container } = renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    await screen.findByRole("option", { name: "desk" });
    expect(container.querySelector("p")).toBeNull();
    await waitFor(() => expect(screen.getByLabelText("Launch node").getAttribute("title")).toBe("Unreachable"));
  });

  it("a_project_without_a_remote_offers_only_its_own_node", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project({ remote: null, machines: [{ machine_id: "m2", name: "desk" }] })} prompt="go" />);
    await screen.findByRole("option", { name: "desk" });
    expect(screen.getAllByRole("option")).toHaveLength(1);
  });

  it("the_clone_picker_is_prefilled_with_the_default_folder_and_stays_editable", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={withoutLaptop()} prompt="go" />);
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(await screen.findByLabelText("Launch node"), { target: { value: "m1" } });
    const folder = (await screen.findByLabelText("Folder")) as HTMLInputElement;
    await waitFor(() => expect(folder.value).toBe("C:/home/NucleOS/Projects"));
    fireEvent.change(folder, { target: { value: "D:/work" } });
    expect(folder.value).toBe("D:/work");
  });

  it("taking_with_the_untouched_default_sends_no_parent_dir", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={withoutLaptop()} prompt="go" />);
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(await screen.findByLabelText("Launch node"), { target: { value: "m1" } });
    const folder = (await screen.findByLabelText("Folder")) as HTMLInputElement;
    await waitFor(() => expect(folder.value).not.toBe(""));
    fireEvent.click(screen.getByRole("button", { name: "Launch" }));
    await waitFor(() => expect(posts("/take")).toHaveLength(1));
    expect(posts("/take")[0][1].body).toBe("{}");
  });

  it("taking_with_an_edited_folder_sends_that_parent_dir_in_the_take_body", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={withoutLaptop()} prompt="go" />);
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(await screen.findByLabelText("Launch node"), { target: { value: "m1" } });
    const folder = (await screen.findByLabelText("Folder")) as HTMLInputElement;
    await waitFor(() => expect(folder.value).not.toBe(""));
    fireEvent.change(folder, { target: { value: "D:/work" } });
    fireEvent.click(screen.getByRole("button", { name: "Launch" }));
    await waitFor(() => expect(posts("/take")).toHaveLength(1));
    expect(posts("/take")[0][1].body).toBe(JSON.stringify({ clone: { parent_dir: "D:/work" } }));
  });

  it("an_empty_folder_disables_launch_and_a_null_default_leaves_the_input_empty", async () => {
    serve(null);
    renderWithQuery(<LaunchTarget project={withoutLaptop()} prompt="go" />);
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(await screen.findByLabelText("Launch node"), { target: { value: "m1" } });
    const folder = (await screen.findByLabelText("Folder")) as HTMLInputElement;
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/central/clone-default"));
    expect(folder.value).toBe("");
    expect((screen.getByRole("button", { name: "Launch" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("the_clone_picker_explanation_is_behind_a_tip_not_in_the_page_text", async () => {
    serve();
    const { container } = renderWithQuery(<LaunchTarget project={withoutLaptop()} prompt="go" />);
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(await screen.findByLabelText("Launch node"), { target: { value: "m1" } });
    await screen.findByLabelText("Folder");
    expect(container.querySelector("p")).toBeNull();
    expect(container.textContent).not.toMatch(/space/);
    fireEvent.focus(screen.getByRole("button", { name: "Folder" }));
    expect(await screen.findByText(/central\.clone_parent_dir/)).toBeTruthy();
    expect(screen.getByText(/path with a space/)).toBeTruthy();
  });

  it("the_clone_picker_is_hidden_when_the_node_already_has_a_local_folder", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project()} prompt="go" />);
    await screen.findByRole("option", { name: "laptop" });
    fireEvent.change(await screen.findByLabelText("Launch node"), { target: { value: "m1" } });
    expect((screen.getByLabelText("Launch node") as HTMLSelectElement).value).toBe("m1");
    expect(screen.queryByLabelText("Folder")).toBeNull();
  });

  it("a_holder_with_no_local_copy_still_renders_by_name", async () => {
    serve();
    renderWithQuery(<LaunchTarget project={project({ machines: [{ machine_id: "m1", name: "laptop" }] })} prompt="go" />);
    const select = (await screen.findByLabelText("Launch node")) as HTMLSelectElement;
    await waitFor(() => expect(select.selectedOptions[0].textContent).toBe("desk"));
  });
});
