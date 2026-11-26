// §spec editor-visual-de-workflows
import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.stubGlobal(
  "DOMMatrixReadOnly",
  class {
    m22 = 1;
    constructor(_transform?: string) {}
  },
);
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));
const guard = vi.hoisted(() => ({ value: { blocked: false, proceed: vi.fn(), stay: vi.fn() } }));
vi.mock("./use-leave-guard", () => ({ useLeaveGuard: () => guard.value }));

import { ApiRefusal } from "../data/client";
import { renderWithQuery } from "../test/harness";
import { WorkflowEditor } from "./WorkflowEditor";

const SOURCE = {
  revision: "r1",
  graph: {
    nodes: [
      { id: "a", type: "command", command: "ls" },
      { id: "b", type: "command", command: "pwd" },
    ],
    edges: [{ from: "a", to: "b" }],
  },
  bodies: {},
  problems: [],
};

function mount(save?: (body: unknown) => unknown) {
  const onExit = vi.fn();
  daemon.apiFetch.mockImplementation(async (path: string, init?: { body?: unknown }) => {
    if (path.endsWith("/graph/source")) return SOURCE;
    if (path.endsWith("/graph/validate")) return { ok: true, errors: [] };
    if (path.endsWith("/graph")) {
      const out = save?.(init?.body);
      if (out instanceof Error) throw out;
      return out ?? { revision: "r2" };
    }
    return undefined;
  });
  renderWithQuery(<WorkflowEditor projectId="p" name="w" onExit={onExit} />);
  return onExit;
}

async function addCommand() {
  await screen.findByRole("button", { name: "Command" });
  fireEvent.click(screen.getByRole("button", { name: "Command" }));
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
  guard.value = { blocked: false, proceed: vi.fn(), stay: vi.fn() };
});

describe("WorkflowEditor", () => {
  it("starts clean, becomes dirty on an edit and saves with the loaded revision", async () => {
    const saved: unknown[] = [];
    mount((body) => {
      saved.push(body);
    });
    await addCommand();
    expect(screen.getByText("Unsaved")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(screen.queryByText("Unsaved")).toBeNull());
    expect(JSON.stringify(saved[0])).toContain('\\"revision\\":\\"r1\\"');
  });

  it("offers reload or keep editing on a revision conflict", async () => {
    let calls = 0;
    mount(() => {
      calls += 1;
      return calls === 1
        ? new ApiRefusal(409, "revision_conflict", "changed", { refusal: "revision_conflict", revision: "r9" })
        : undefined;
    });
    await addCommand();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Changed on disk");
    fireEvent.click(screen.getByRole("button", { name: "Keep editing" }));
    expect(screen.queryByText("Changed on disk")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(screen.queryByText("Unsaved")).toBeNull());
  });

  it("asks before closing a dirty draft, and closes a clean one at once", async () => {
    const onExit = mount();
    await screen.findByRole("button", { name: "Command" });
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onExit).toHaveBeenCalledTimes(1);
    await addCommand();
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onExit).toHaveBeenCalledTimes(1);
    expect(await screen.findByText("Discard changes?")).toBeTruthy();
  });

  it("undoes an edit", async () => {
    mount();
    await addCommand();
    fireEvent.click(screen.getByRole("button", { name: "Undo" }));
    expect(screen.queryByText("Unsaved")).toBeNull();
  });
});
