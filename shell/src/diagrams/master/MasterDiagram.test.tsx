import { leftToRight, travelPath } from "./Skeleton";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), openStream: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import { createAppQueryClient } from "../../app/queryClient";
import type { StateMachine } from "../../data/project-states";
import { MasterDiagram } from "./MasterDiagram";
import { blindSpot, commitStrip, currentState, proofQuality, stateLabel, type PostgateData } from "./model";

const EDGES: [string, string][] = [
  ["Idle", "Held"],
  ["Idle", "Covered"],
  ["Idle", "Running"],
  ["Held", "Running"],
  ["Running", "Green"],
  ["Running", "FlakeCheck"],
  ["FlakeCheck", "Green"],
  ["FlakeCheck", "Bisect"],
  ["Bisect", "Probe"],
  ["Probe", "Bisect"],
  ["Bisect", "Reported"],
  ["Reported", "Reverting"],
  ["Reverting", "Reverted"],
  ["Reverting", "Reported"],
  ["Reverted", "FixBranch"],
  ["Reported", "Green"],
];

function machine(edges = EDGES): StateMachine {
  return {
    table: "PostgateState",
    column: "enum",
    states: [...new Set(edges.flat())].sort(),
    transitions: edges.map(([from, to]) => ({ from, to, function: null, path: "core/src/x.rs", line: 1 })),
  };
}

function gate(over: Partial<PostgateData> = {}): PostgateData {
  return {
    target: "master",
    last_green: "aaa",
    running: null,
    red_groups: [],
    red_since: null,
    red_sha: null,
    red_base: null,
    phase: null,
    culprit: null,
    candidates: [],
    also_suspect: [],
    ...over,
  };
}

const bisecting = gate({
  red_since: "bbb",
  red_sha: "eee",
  phase: "bisect",
  probe_sha: "ddd",
  probes: [
    { sha: "ccc", verdict: "green" },
    { sha: "ddd", verdict: "inconclusive" },
  ],
});

describe("master model", () => {
  it("names the state the data points at", () => {
    expect(currentState(gate())).toBe("green");
    expect(currentState(gate({ last_green: null }))).toBe("idle");
    expect(currentState(gate({ running: "bbb" }))).toBe("running");
    expect(currentState(gate({ held: "busy" }))).toBe("held");
    expect(currentState(gate({ covered_sha: "bbb" }))).toBe("covered");
    expect(currentState(bisecting)).toBe("probe");
    expect(currentState(gate({ red_since: "bbb", fix_branch: "fix/x" }))).toBe("fix_branch");
    expect(stateLabel("FlakeCheck")).toBe("flake_check");
  });

  it("admits a green that may be covered or held", () => {
    expect(blindSpot(gate())).toBe("covered or held");
    expect(blindSpot(gate({ covered_sha: null, held: null }))).toBeNull();
    expect(blindSpot(bisecting)).toBeNull();
  });

  it("orders the strip from last green to tip, with the probe verdicts", () => {
    expect(commitStrip(bisecting).map((c) => [c.sha, c.mark])).toEqual([
      ["aaa", "green"],
      ["bbb", "red"],
      ["ccc", "green"],
      ["ddd", "inconclusive"],
      ["eee", "red"],
    ]);
  });

  it("says how the culprit was proved", () => {
    expect(proofQuality(bisecting)).toBeNull();
    expect(proofQuality({ ...bisecting, culprit: "ddd" })).toMatchObject({ kind: "elimination", inconclusive: 1 });
    expect(proofQuality({ ...bisecting, culprit: "eee" })?.kind).toBe("measured");
    expect(proofQuality(gate({ culprit: "bbb", red_since: "bbb" }))?.kind).toBe("unknown");
  });
});

let answers: { machines: StateMachine[]; postgate: PostgateData | null; tasks: unknown[] };

beforeEach(() => {
  answers = { machines: [machine()], postgate: bisecting, tasks: [] };
  daemon.openStream.mockReset();
  daemon.openStream.mockImplementation(() => new Promise(() => {}));
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path.endsWith("/map/states")) return { root: "/p", files_read: 1, machines: answers.machines };
    if (path.endsWith("/rules")) return { postgate: answers.postgate };
    if (path.endsWith("/tasks")) return { tasks: answers.tasks };
    throw new Error(`unexpected ${path}`);
  });
});

function view() {
  return render(
    <QueryClientProvider client={createAppQueryClient()}>
      <MasterDiagram projectId="p1" />
    </QueryClientProvider>,
  );
}

const node = (name: string) => document.querySelector(`[data-node="${name}"]`);

describe("MasterDiagram", () => {
  it("draws the extracted machine with the current state lit", async () => {
    view();
    await screen.findByRole("img", { name: "Post-merge gate state machine" });
    await waitFor(() => expect(node("probe")?.getAttribute("data-current")).toBe("true"));
    expect(document.querySelectorAll("[data-node]")).toHaveLength(12);
    expect(document.querySelectorAll('[data-current="true"]')).toHaveLength(1);
    expect(screen.getByRole("img", { name: "Commits from last green to tip" })).toBeTruthy();
    expect(document.querySelector('[data-stale="true"]')).toBeNull();
  });

  it("draws a state the code adds, without being told its name", async () => {
    answers.machines = [machine([...EDGES, ["Reported", "Parked"]])];
    view();
    await waitFor(() => expect(node("parked")).not.toBeNull());
  });

  it("draws held and covered unlike idle and green", async () => {
    view();
    await waitFor(() => expect(node("held")).not.toBeNull());
    expect(node("held")?.querySelector("[data-held]")).not.toBeNull();
    expect(node("idle")?.querySelector("[data-held]")).toBeNull();
    expect(node("covered")?.innerHTML).not.toBe(node("idle")?.innerHTML);
    expect(node("covered")?.childElementCount).toBeGreaterThan(node("idle")?.childElementCount ?? 0);
  });

  it("shows the incident ticket with its holder, and no other ticket", async () => {
    const task = { key: "master-red", kind: "incident", title: "master is red", status: "claimed" };
    const holder = { holder_kind: "run", holder_id: "42", holder_worktree: null, offered_to: null };
    answers.tasks = [
      { id: 7, ...task, ...holder },
      { id: 8, ...task, ...holder, key: "other" },
    ];
    view();
    await waitFor(() => expect(document.querySelector('[data-incident="7"]')).not.toBeNull());
    expect(document.querySelector('[data-incident="7"]')?.textContent).toContain("held by run 42");
    expect(document.querySelector('[data-incident="8"]')).toBeNull();
  });

  it("marks the skeleton stale when the daemon is in a state it lacks", async () => {
    answers.machines = [machine(EDGES.filter(([from, to]) => from !== "Probe" && to !== "Probe"))];
    view();
    await waitFor(() => expect(document.querySelector('[data-stale="true"]')).not.toBeNull());
  });

  it("says so when the code declares no machine, and still shows the commits", async () => {
    answers.machines = [];
    view();
    await screen.findByText("No post-merge state machine in the code");
    await screen.findByRole("img", { name: "Commits from last green to tip" });
    expect(screen.queryByRole("img", { name: "Post-merge gate state machine" })).toBeNull();
  });
});

describe("back links", () => {
  it("draws a leftward segment octilinear and walks it in the direction of travel", () => {
    const segment = { from: { x: 200, y: 40 }, to: { x: 100, y: 90 } };
    expect(leftToRight(segment)).toEqual({ from: segment.to, to: segment.from });
    expect(travelPath(segment).startsWith("M200 40")).toBe(true);
  });
});
