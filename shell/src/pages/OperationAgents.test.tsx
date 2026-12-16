import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn(), openStream: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));
vi.mock("../data/system", () => ({ useProjects: () => ({ data: [] }) }));
vi.mock("../diagrams/common/useOps", () => ({
  useOpsLive: () => ({ snapshot: null, recent: [], store: undefined, seq: 0 }),
  useOpsSnapshot: () => ({ snapshot: null }),
}));
vi.mock("../diagrams/journey/JourneyStrip", () => ({ JourneyStrip: () => <span>journey</span> }));
vi.mock("../diagrams/capacity/Capacity", () => ({ Capacity: () => <span>queues</span> }));

import { GROUP_THRESHOLD } from "../fleet/limits";
import { child, line, metricsOf, ndjson, node, snapshot } from "../fleet/test-fixtures";
import type { FleetEvent, TranscriptPage } from "../fleet/types";
import { daemonFetch, daemonState, renderWithRouter } from "../test/harness";
import { Operation } from "./Operation";
import { layerAbove, validateOperationSearch } from "./operationSearch";

const enc = new TextEncoder();
const ALL = { stop: true, open_run: true, full_transcript: true, pin: true };

function openPipe() {
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const stream = new ReadableStream<Uint8Array>({ start: (c) => void (controller = c) });
  return {
    stream,
    send: (...events: FleetEvent[]) => controller.enqueue(enc.encode(ndjson(...events))),
    end: () => controller.close(),
  };
}

function respond(extra: (path: string) => unknown = () => undefined) {
  const shared = daemonFetch(daemonState());
  return async (path: string, init?: RequestInit) => {
    if (path === "/concurrency") return { house: { limit: 8, held: 3 }, projects: [] };
    if (path === "/jobs/7") return { id: 7, status: "running", items: [{ run_id: 12 }] };
    const answered = extra(path);
    if (answered !== undefined) return answered;
    return await shared(path, init);
  };
}

beforeEach(() => {
  for (const mock of Object.values(daemon)) mock.mockReset();
  daemon.apiFetch.mockImplementation(respond());
  daemon.apiText.mockResolvedValue("");
});
afterEach(cleanup);

async function open(path: string, ...first: FleetEvent[]) {
  const pipe = openPipe();
  daemon.openStream.mockResolvedValue(pipe.stream);
  const view = await renderWithRouter(<Operation />, { initialPath: path });
  if (first.length > 0) await act(async () => pipe.send(...first));
  return { pipe, ...view };
}

describe("Operation agents", () => {
  it("lists every session, roots and children, and opens one in the drawer", async () => {
    const root = node("daemon:run-1", { label: "alpha" });
    const { router } = await open("/operation?layer=agents", snapshot([root, child("cc:k", root, { label: "chunk 2", state: "idle" })]));
    expect(await screen.findByRole("button", { name: "alpha, running" })).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "chunk 2, waiting for you" }));
    expect(await screen.findByRole("dialog", { name: "Node chunk 2" })).toBeDefined();
    expect(router.state.location.search).toEqual({ layer: "agents", node: "cc:k" });
  });

  it("filters by project from the address, and offers the way back", async () => {
    const { router } = await open("/operation?layer=agents&project=gone", snapshot([node("a", { label: "alpha" })]));
    fireEvent.click(await screen.findByRole("button", { name: "Show all projects" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ layer: "agents" }));
    expect(await screen.findByRole("button", { name: "alpha, running" })).toBeDefined();
  });

  it("folds finished children until asked", async () => {
    const root = node("a", { label: "alpha" });
    // One more than the fleet's fold threshold: fewer are drawn directly.
    const kids = Array.from({ length: GROUP_THRESHOLD + 1 }, (_, i) => child(`k${i}`, root, { label: `kid ${i}`, state: "done" }));
    await open("/operation?layer=agents", snapshot([root, ...kids]));
    const group = await screen.findByRole("button", { name: `✓ ${kids.length} finished` });
    expect(screen.queryByRole("button", { name: "kid 0, done" })).toBeNull();
    fireEvent.click(group);
    expect(screen.getByRole("button", { name: "kid 0, done" })).toBeDefined();
  });
});

describe("Operation node drawer", () => {
  it("shows what a fleet card shows, with its actions, and closes", async () => {
    const one = node("a", { label: "alpha", role: "reviewer", run_id: 4, capabilities: ALL });
    const { router } = await open("/operation?node=a", snapshot([one], { a: [line("tool", "Read x.rs")] }, [metricsOf("a")]));
    const drawer = await screen.findByRole("dialog", { name: "Node alpha" });
    expect(within(drawer).getByText("reviewer")).toBeDefined();
    expect(within(drawer).getByText("claude-code · sonnet-5.5")).toBeDefined();
    expect(within(drawer).getByText("ctx 96k")).toBeDefined();
    expect(within(drawer).getByText("$0.71")).toBeDefined();
    expect(within(drawer).getByText("Read x.rs")).toBeDefined();
    for (const name of ["Open the full transcript", "Open the run", "Pin this tree", "Stop alpha"]) {
      expect(within(drawer).getByLabelText(name)).toBeDefined();
    }
    fireEvent.keyDown(document.body, { key: "Escape" });
    await waitFor(() => expect(router.state.location.search).toEqual({}));
  });

  it("opens the session of a job's run", async () => {
    await open("/operation?job=7", snapshot([node("a", { label: "other" }), node("daemon:run-12", { label: "job step", run_id: 12 })]));
    expect(await screen.findByRole("dialog", { name: "Node job step" })).toBeDefined();
  });

  it("says so when the named session is not listed", async () => {
    await open("/operation?node=nope", snapshot([]));
    expect(await screen.findByText("This session is no longer listed")).toBeDefined();
  });

  it("does not open the fleet stream when nothing shows sessions", async () => {
    await open("/operation");
    expect(daemon.openStream).not.toHaveBeenCalled();
  });
});

describe("Operation fleet stream", () => {
  it("opens the live stream, and shows the empty state only once an empty snapshot arrives", async () => {
    const { pipe } = await open("/operation?layer=agents");
    expect(daemon.openStream).toHaveBeenCalledWith("/fleet/live", expect.any(AbortSignal));
    expect(screen.queryByText("Nothing is running")).toBeNull();
    await act(async () => pipe.send(snapshot([])));
    expect(await screen.findByText("Nothing is running")).toBeDefined();
    expect(screen.getByText("● live")).toBeDefined();
  });

  it("shows the slots", async () => {
    await open("/operation?layer=agents", snapshot([node("a", { label: "alpha" })]));
    expect(await screen.findByText("3 of 8 slots held, room for 5")).toBeDefined();
  });

  it("says reconnecting when the stream drops, without losing the list", async () => {
    const { pipe } = await open("/operation?layer=agents", snapshot([node("a", { label: "alpha" })]));
    await screen.findByRole("button", { name: "alpha, running" });
    await act(async () => pipe.end());
    expect(await screen.findByText("◌ reconnecting…")).toBeDefined();
    expect(screen.getByRole("button", { name: "alpha, running" })).toBeDefined();
  });

  it("after three failed reconnects with nothing to show, says the stream cannot be reached", async () => {
    daemon.openStream.mockRejectedValue(new Error("down"));
    await renderWithRouter(<Operation />, { initialPath: "/operation?layer=agents" });
    expect(screen.queryByText("Can't reach the fleet stream, retrying")).toBeNull();
    // Attempts fail at 0 s, 1 s and 3 s of the real backoff (1, 2 s): the third is the note.
    expect(await screen.findByText("Can't reach the fleet stream, retrying", {}, { timeout: 6000 })).toBeDefined();
    expect(screen.getByText("◌ reconnecting…")).toBeDefined();
  }, 10_000);

  it("announces a session waiting for you, politely", async () => {
    const a = node("a", { label: "alpha" });
    const { pipe } = await open("/operation?layer=agents", snapshot([a]));
    await screen.findByRole("button", { name: "alpha, running" });
    await act(async () => pipe.send({ t: "node", node: { ...a, state: "idle" } }));
    const region = document.querySelector("[aria-live='polite']:not(.ui-toaster)")!;
    expect(region.textContent).toBe("alpha is waiting for you");
  });

  it("filters by project and by Active only, and says when nothing matches", async () => {
    await open(
      "/operation?layer=agents",
      snapshot([
        node("a", { label: "alpha", project: "nucleos" }),
        node("c", { label: "gamma", project: "other", state: "done" }),
      ]),
    );
    await screen.findByRole("button", { name: "alpha, running" });
    fireEvent.change(screen.getByLabelText("Project"), { target: { value: "other" } });
    await waitFor(() => expect(screen.queryByRole("button", { name: "alpha, running" })).toBeNull());
    expect(screen.getByRole("button", { name: "gamma, done" })).toBeDefined();
    fireEvent.click(screen.getByRole("switch", { name: "Active only" }));
    expect(await screen.findByText("Nothing matches this project")).toBeDefined();
    expect(screen.queryByText("Nothing is running")).toBeNull();
  });
});

describe("Operation node drawer, live", () => {
  it("shows the lines of its own session only", async () => {
    const { pipe } = await open("/operation?node=a", snapshot([node("a", { label: "alpha" }), node("b", { label: "beta" })]));
    const drawer = await screen.findByRole("dialog", { name: "Node alpha" });
    await act(async () => pipe.send({ t: "lines", node_id: "b", lines: [line("tool", "Read y.rs")] }));
    await act(async () => pipe.send({ t: "lines", node_id: "a", lines: [line("tool", "Read x.rs")] }));
    expect(within(drawer).getByText("Read x.rs")).toBeDefined();
    expect(within(drawer).queryByText("Read y.rs")).toBeNull();
  });

  it("opens the transcript panel, and Escape closes it before the drawer", async () => {
    daemon.apiFetch.mockImplementation(
      respond((path) =>
        path === "/fleet/nodes/cc%3Ar/transcript"
          ? ({ entries: [{ kind: "text", text: "from the page", detail: null }], before: null } satisfies TranscriptPage)
          : undefined,
      ),
    );
    await open("/operation?node=cc:r", snapshot([node("cc:r", { label: "nucleos-37", capabilities: ALL, run_id: 7 })]));
    fireEvent.click(await screen.findByRole("button", { name: "Open the full transcript" }));
    expect(await screen.findByText("from the page")).toBeDefined();
    expect(screen.getByRole("complementary", { name: "Transcript of nucleos-37" })).toBeDefined();
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("complementary")).toBeNull());
    expect(screen.getByRole("dialog", { name: "Node nucleos-37" })).toBeDefined();
  });

  it("closes the transcript panel when its session leaves the tree", async () => {
    daemon.apiFetch.mockImplementation(respond((path) => (path.startsWith("/fleet/nodes/") ? { entries: [], before: null } : undefined)));
    const { pipe } = await open("/operation?node=cc:r", snapshot([node("cc:r", { label: "leaver", capabilities: ALL, run_id: 7 })]));
    fireEvent.click(await screen.findByRole("button", { name: "Open the full transcript" }));
    expect(await screen.findByRole("complementary", { name: "Transcript of leaver" })).toBeDefined();
    await act(async () => pipe.send({ t: "removed", node_id: "cc:r" }));
    await waitFor(() => expect(screen.queryByRole("complementary")).toBeNull());
    expect(screen.getByText("This session is no longer listed")).toBeDefined();
  });

  it("pins a root through the pin route and reflects the stream's pinned flag; a child cannot be pinned", async () => {
    const root = node("cc:r", { label: "nucleos-37", capabilities: ALL, run_id: 7 });
    const kid = child("cc:k", root, { label: "kid", capabilities: { ...ALL, pin: false } });
    const { pipe } = await open("/operation?node=cc:r", snapshot([root, kid]));
    const drawer = await screen.findByRole("dialog", { name: "Node nucleos-37" });
    fireEvent.click(within(drawer).getByRole("button", { name: "Pin this tree" }));
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/fleet/pins/cc%3Ar", { method: "POST" }));
    await act(async () => pipe.send({ t: "node", node: { ...root, pinned: true } }));
    expect(within(drawer).getByRole("button", { name: "Pin this tree" }).getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(within(drawer).getByRole("button", { name: "kid" }));
    const kidDrawer = await screen.findByRole("dialog", { name: "Node kid" });
    expect(within(kidDrawer).queryByRole("button", { name: "Pin this tree" })).toBeNull();
  });

  it("offers only what the session's capabilities say, whatever its harness", async () => {
    await open("/operation?node=x:1", snapshot([node("x:1", { label: "stranger", harness: "brand-new-harness", capabilities: { ...ALL, stop: false } })]));
    const drawer = await screen.findByRole("dialog", { name: "Node stranger" });
    expect(within(drawer).queryByRole("button", { name: /^Stop / })).toBeNull();
    expect(within(drawer).getByRole("button", { name: "Open the full transcript" })).toBeDefined();
  });
});

describe("Operation address of sessions", () => {
  it("names the agents layer, a node or a job", () => {
    expect(validateOperationSearch({ layer: "agents", node: "claude:s1" })).toEqual({ layer: "agents", node: "claude:s1" });
    expect(validateOperationSearch({ job: "7" })).toEqual({ job: 7 });
    expect(validateOperationSearch({ job: "x" })).toEqual({});
    expect(validateOperationSearch({ node: "a", job: 7 })).toEqual({ node: "a" });
  });

  it("keeps the drawer open going up", () => {
    expect(layerAbove({ layer: "agents", node: "a" })).toEqual({ node: "a" });
    expect(layerAbove({ tree: "t1", job: 7 })).toEqual({ layer: "trees", job: 7 });
    expect(layerAbove({ node: "a" })).toBeNull();
  });
});
