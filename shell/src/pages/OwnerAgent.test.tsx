// §spec agente-nas-abas-do-dono
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { NO_PROJECT } from "../data/browser-tabs";
import { resetChosenProjects, useOwnerTabs, type OwnerTabRow } from "../data/browser-owner-agent";
import { renderWithQuery } from "../test/harness";
import { OwnerAgentBar } from "./OwnerAgentBar";
import { TabBindingPicker } from "./TabBindingPicker";

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), apiFetch: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  apiFetch: mocks.apiFetch,
}));
vi.mock("../data/system", () => ({
  useProjects: () => ({ data: [{ project_id: "alpha" }, { project_id: "beta" }] }),
}));

function row(over: Partial<OwnerTabRow> = {}): OwnerTabRow {
  return {
    tab: "t1",
    project: "alpha",
    conversation_id: "c1",
    tree_id: null,
    title: "Example",
    url: "https://example.com/",
    site: "example.com",
    state: "leased",
    ...over,
  };
}

const bindable = {
  conversations: [{ id: "c1", title: "Plan the trip" }],
  trees: [{ id: "tr1", title: "Refactor", state: "running" }],
};

function route(path: string) {
  return mocks.apiFetch.mock.calls.filter(([p]) => p === path);
}

beforeEach(() => {
  mocks.invoke.mockReset();
  mocks.invoke.mockResolvedValue(undefined);
  mocks.apiFetch.mockReset();
  mocks.apiFetch.mockImplementation(async (path: string) =>
    path.startsWith("/browser/embedded/bindable") ? bindable : { tabs: [] },
  );
  resetChosenProjects();
});

afterEach(() => resetChosenProjects());

describe("the binding picker", () => {
  it("a projectless tab can pick any project, and the subject stays disabled until it does", async () => {
    renderWithQuery(<TabBindingPicker tabId="t1" url="https://example.com/" scope={NO_PROJECT} row={undefined} />);
    const project = screen.getByLabelText("Agent project") as HTMLSelectElement;
    const subject = screen.getByLabelText("Agent conversation") as HTMLSelectElement;
    expect([...project.options].map((o) => o.value)).toEqual(["", "alpha", "beta"]);
    expect(subject.disabled).toBe(true);

    await act(async () => {
      fireEvent.change(project, { target: { value: "beta" } });
    });
    await waitFor(() => expect(route("/browser/embedded/bindable?project=beta")).toHaveLength(1));
    await waitFor(() =>
      expect(([...subject.options].map((o) => o.value))).toEqual(["", "c:c1", "t:tr1"]),
    );
    expect(subject.disabled).toBe(false);
  });

  it("a tab in the scope of a project has no project picker and asks only for that project", async () => {
    renderWithQuery(<TabBindingPicker tabId="t1" url="https://example.com/" scope="alpha" row={undefined} />);
    expect(screen.queryByLabelText("Agent project")).toBeNull();
    await waitFor(() => expect(route("/browser/embedded/bindable?project=alpha")).toHaveLength(1));
  });

  it("picking a conversation binds it, a tree binds a tree, and None unbinds", async () => {
    renderWithQuery(<TabBindingPicker tabId="t1" url="https://example.com/" scope="alpha" row={undefined} />);
    const subject = screen.getByLabelText("Agent conversation") as HTMLSelectElement;
    await waitFor(() => expect(subject.options.length).toBe(3));

    fireEvent.change(subject, { target: { value: "c:c1" } });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith("browser_tab_bind", {
        tabId: "t1",
        conversationId: "c1",
        treeId: null,
        project: "alpha",
        url: "https://example.com/",
      }),
    );

    fireEvent.change(subject, { target: { value: "t:tr1" } });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith(
        "browser_tab_bind",
        expect.objectContaining({ conversationId: null, treeId: "tr1" }),
      ),
    );

    fireEvent.change(subject, { target: { value: "" } });
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("browser_tab_unbind", { tabId: "t1" }));
  });

  it("the shown choice is the daemon's row", async () => {
    renderWithQuery(
      <TabBindingPicker tabId="t1" url="https://example.com/" scope="alpha" row={row({ state: "idle" })} />,
    );
    const subject = screen.getByLabelText("Agent conversation") as HTMLSelectElement;
    await waitFor(() => expect(subject.value).toBe("c:c1"));
  });
});

describe("Retomar and Devolver", () => {
  it("the bar changes only after the daemon has answered", async () => {
    let release: (v: unknown) => void = () => {};
    let rows: OwnerTabRow[] = [row({ state: "leased" })];
    mocks.apiFetch.mockImplementation((path: string) => {
      if (path === "/browser/embedded/tabs") return Promise.resolve({ tabs: rows });
      if (path === "/browser/embedded/tabs/t1/pause") {
        return new Promise((resolve) => {
          release = resolve;
        });
      }
      return Promise.resolve({});
    });
    // Fed by the real rows query, the way the page is.
    function Bar() {
      const found = useOwnerTabs().rowOf("t1");
      return found === undefined ? null : <OwnerAgentBar row={found} />;
    }
    renderWithQuery(<Bar />);
    expect(await screen.findByText("Agente a conduzir")).toBeDefined();

    fireEvent.click(screen.getByRole("button", { name: "Retomar" }));
    await waitFor(() => expect(route("/browser/embedded/tabs/t1/pause")).toHaveLength(1));
    // Asked, not answered: still the agent's.
    expect(screen.getByText("Agente a conduzir")).toBeDefined();
    expect(screen.queryByRole("button", { name: "Devolver" })).toBeNull();

    rows = [row({ state: "human" })];
    await act(async () => release({ tab: "t1", state: "human" }));
    expect(await screen.findByRole("button", { name: "Devolver" })).toBeDefined();
    expect(screen.queryByText("Agente a conduzir")).toBeNull();
  });

  it("Devolver posts the resume", async () => {
    mocks.apiFetch.mockResolvedValue({ tab: "t1", state: "idle" });
    renderWithQuery(<OwnerAgentBar row={row({ state: "human" })} />);
    fireEvent.click(screen.getByRole("button", { name: "Devolver" }));
    await waitFor(() => expect(route("/browser/embedded/tabs/t1/resume")).toHaveLength(1));
  });

  it("a refused pause leaves the bar as it was", async () => {
    mocks.apiFetch.mockRejectedValue(new Error("409"));
    renderWithQuery(<OwnerAgentBar row={row({ state: "busy" })} />);
    fireEvent.click(screen.getByRole("button", { name: "Retomar" }));
    await waitFor(() => expect(route("/browser/embedded/tabs/t1/pause")).toHaveLength(1));
    expect(screen.getByText("Agente a conduzir")).toBeDefined();
  });
});
