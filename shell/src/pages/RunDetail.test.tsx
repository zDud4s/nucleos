import { act } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({
  apiFetch: vi.fn(),
  apiText: vi.fn(),
  apiStream: vi.fn(),
  probeHealth: vi.fn(),
}));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { ApiUnavailable } from "../data/client";
import { keys } from "../data/keys";
import type { RunDiff } from "../data/useRunDiff";
import type {
  BriefingItem,
  RunBriefing,
  RunDetail,
  RunStop,
  RunTailChunk,
} from "../data/runs";
import { daemonFetch, daemonState, project, renderApp } from "../test/harness";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.apiStream.mockReset();
  daemon.probeHealth.mockReset();

  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  localStorage.clear();
});

/* ------------------------------------------------------------- fixtures -- */

function detail(overrides: Partial<RunDetail> = {}): RunDetail {
  return {
    id: 5,
    project_id: "alpha",
    status: "completed",
    gate_status: "passed",
    gate_exit_code: 0,
    gate_output: null,
    exit_code: 0,
    stdout: "done",
    stderr: null,
    session_id: "s-1",
    cost_usd: 0.0123,
    input_tokens: 1200,
    output_tokens: 300,
    cache_read_tokens: 8000,
    num_turns: 3,
    context_fill: 40_000,
    steerable: false,
    successor_run_id: null,
    authored_prompt_estimate: 10_500,
    cli_own_estimate: 18_700,
    lineage: [],
    lineage_truncated: false,
    part_of: null,
    ...overrides,
  };
}

/**
 * One run's routes, over the shared responder.
 *
 * `tail` is a function of the offset rather than a queue of answers: the shell
 * polls, so the tail is asked repeatedly and in an order nobody controls, and a
 * queue of one-shot answers runs out halfway through the second tick. Asked-for
 * paths are recorded so a test can prove which cursor was sent.
 */
function detailFetch(
  run: RunDetail,
  tail: (since: number) => RunTailChunk | undefined,
  asked: string[],
  stop?: RunStop,
  briefing?: RunBriefing,
  diff: RunDiff | Error = diffList([]),
): (path: string, init?: RequestInit) => Promise<unknown> {
  const shared = daemonFetch(daemonState({ projects: [project({ project_id: "alpha" })] }));
  return async (path, init) => {
    if (init?.method !== undefined && init.method !== "GET") return await shared(path, init);
    if (path === `/runs/${run.id}`) return run;
    if (path === `/runs/${run.id}/diff`) {
      if (diff instanceof Error) throw diff;
      return diff;
    }
    // Refused when a test passes none, deliberately: that is the shape of every
    // test written before this route existed, and serving them a report would
    // hide the thing worth pinning — that the block stays silent rather than
    // drawing a failure over a page that is fine.
    if (path === `/runs/${run.id}/stop`) {
      if (stop === undefined) throw new Error("no stop report for this run");
      return stop;
    }
    if (path === `/runs/${run.id}/knowledge`) {
      if (briefing === undefined) throw new Error("no briefing for this run");
      return briefing;
    }
    const cursor = new RegExp(`^/runs/${run.id}/tail\\?since=(\\d+)$`).exec(path);
    if (cursor !== null) {
      asked.push(path);
      return tail(Number(cursor[1]));
    }
    if (path.startsWith("/runs?")) return [];
    if (path === "/presets") return [];
    return await shared(path, init);
  };
}

/** A `GET /runs/{id}/diff` answer. */
function diffList(files: RunDiff["files"], truncated = false): RunDiff {
  return { v: 1, base: "abc", head: "def", files, truncated };
}

/** What `apiStream` hands back for one file's diff: the response, so `X-Truncated` can be read. */
function diffText(text: string, truncated = false): Response {
  return new Response(text, { headers: truncated ? { "X-Truncated": "1" } : {} });
}

/** The daemon has no live tail for this run — a 204, which `apiFetch` hands back as `undefined`. */
const NO_TAIL = () => undefined;

/**
 * A stop report, with every kind-specific field at `null` unless a case names it.
 *
 * That default is the contract and not laziness: the daemon sends every field
 * present and null rather than omitting the ones a kind does not use, so a
 * fixture that left them out would let a component read `undefined` under a type
 * promising otherwise — and pass.
 */
function stopReport(overrides: Partial<RunStop> = {}): RunStop {
  return {
    run_id: 5,
    status: "completed",
    kind: "completed",
    summary: "the run completed",
    decisions_recorded: true,
    gate: null,
    timeout: null,
    leading_up: null,
    exit_code: null,
    stderr_tail: null,
    successor_run_id: null,
    ...overrides,
  };
}

function briefing(overrides: Partial<RunBriefing> = {}): RunBriefing {
  return {
    run_id: 5,
    mode: "standalone",
    traced: true,
    reason: null,
    items: [],
    ...overrides,
  };
}

function briefingItem(overrides: Partial<BriefingItem> = {}): BriefingItem {
  return {
    knowledge_id: 41,
    shown: true,
    s_fts: 0.81,
    s_sim: 0.62,
    s_scope: 0.2,
    s_structure: 0.55,
    s_recency: 0.1,
    s_use: 0.33,
    at: "2026-09-30T10:00:00Z",
    layer: "project",
    kind: "instruction",
    scope_kind: "project",
    scope_id: "alpha",
    source: "owner",
    status: "approved",
    observations: 3,
    title: "Prefer the narrow gate",
    body: "Run only the tests selected for this change.",
    ...overrides,
  };
}

/* ---------------------------------------------------------- run briefing -- */

describe("RunDetail — what it was told", () => {
  it("shows the lines a run was told with the five signals apart, and the lines that lost", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail(),
        NO_TAIL,
        [],
        undefined,
        briefing({
          items: [
            briefingItem(),
            briefingItem({
              knowledge_id: 42,
              shown: false,
              s_fts: 0.12,
              s_sim: 0.0,
              s_scope: 0.44,
              s_structure: 0.67,
              s_recency: 0.23,
              s_use: 0.91,
              title: "Keep the wider suite for later",
              body: "The full suite belongs to final verification.",
            }),
          ],
        }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    const shownHeading = await screen.findByRole("heading", { name: "Shown to the run" });
    const leftOutHeading = screen.getByRole("heading", { name: "Offered and left out" });
    expect(
      within(shownHeading.closest("section") as HTMLElement).getByText("Prefer the narrow gate"),
    ).toBeDefined();
    expect(
      within(leftOutHeading.closest("section") as HTMLElement).getByText(
        "Keep the wider suite for later",
      ),
    ).toBeDefined();

    const shownItem = screen.getByText("Prefer the narrow gate").closest("li") as HTMLElement;
    for (const label of ["text match", "similarity", "scope", "structure", "recency", "use"]) {
      expect(within(shownItem).getByText(label)).toBeDefined();
    }
    for (const value of ["0.81", "0.62", "0.20", "0.55", "0.10", "0.33"]) {
      expect(within(shownItem).getByText(value)).toBeDefined();
    }
    expect(screen.queryByText("1.99")).toBeNull();
    expect(screen.queryByText("2.37")).toBeNull();
  });

  it("a run whose context leaves no trace says so rather than showing an empty list", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail(),
        NO_TAIL,
        [],
        undefined,
        briefing({ traced: false, reason: "no_trace_context" }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByTitle("This kind of run is briefed without a trace.")).toBeDefined();
    expect(screen.queryByRole("heading", { name: "Shown to the run" })).toBeNull();
  });

  it("says when the trace is past its retention window", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail(),
        NO_TAIL,
        [],
        undefined,
        briefing({ traced: false, reason: "past_retention" }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(
      await screen.findByTitle("The briefing trace is past its retention window and was deleted."),
    ).toBeDefined();
  });

  it("says when nothing was on offer", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail(),
        NO_TAIL,
        [],
        undefined,
        briefing({ traced: true, reason: "nothing_offered" }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(
      await screen.findByTitle("Nothing was on offer: no approved knowledge in scope."),
    ).toBeDefined();
  });

  it("a briefing that cannot be read leaves the page as it was", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText("Test gate")).toBeDefined();
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/runs/5/knowledge"));
    expect(screen.queryByText("What it was told")).toBeNull();
  });

  it("a body opens only when asked", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail(), NO_TAIL, [], undefined, briefing({ items: [briefingItem()] })),
    );

    await renderApp({ initialPath: "/runs/5" });

    const title = await screen.findByText("Prefer the narrow gate");
    const item = title.closest("li") as HTMLElement;
    expect(within(item).queryByText("Run only the tests selected for this change.")).toBeNull();
    const disclosure = within(item).getByRole("button", { name: "Show body" });
    expect(disclosure.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(disclosure);
    expect(within(item).getByText("Run only the tests selected for this change.")).toBeDefined();
    expect(disclosure.getAttribute("aria-expanded")).toBe("true");
  });
});

/* ----------------------------------------------------------------- gate -- */

describe("RunDetail — the gate", () => {
  it("shows what ran and a shadow advice that differs", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({
          runner: "claude",
          model: "sonnet",
          effort: "high",
          route_mode: "shadow",
          advised_runner: "claude",
          advised_model: "haiku",
          advised_effort: "low",
        }),
        NO_TAIL,
        [],
      ),
    );
    await renderApp({ initialPath: "/runs/5" });
    expect(await screen.findByText("claude · sonnet · high")).toBeDefined();
    expect(screen.getByText("claude · haiku · low", { exact: false })).toBeDefined();
    expect(screen.getByText("shadow")).toBeDefined();
    expect(screen.getByTitle("Differs from what ran")).toBeDefined();
  });

  it("says a shadow advice matched when it did", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({
          runner: "claude", model: "sonnet", effort: "high", route_mode: "shadow",
          advised_runner: "claude", advised_model: "sonnet", advised_effort: "high",
        }),
        NO_TAIL,
        [],
      ),
    );
    await renderApp({ initialPath: "/runs/5" });
    expect(await screen.findByTitle("Matches what ran")).toBeDefined();
  });

  it("says when the router gave no usable advice, and lists what had already failed", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({ route_mode: "shadow", route_decision_id: null, route_failed: '["sonnet@low","opus"]' }),
        NO_TAIL,
        [],
      ),
    );
    const first = await renderApp({ initialPath: "/runs/5" });
    expect(await screen.findByTitle("No usable advice; ran as configured")).toBeDefined();
    expect(screen.getByText("Failed before: sonnet@low, opus")).toBeDefined();
    expect(screen.queryByText("Router advised")).toBeNull();
    first.unmount?.();
  });

  it("renders no router section when every field is null", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, []));
    await renderApp({ initialPath: "/runs/5" });
    await screen.findByText("Details");
    expect(screen.queryByText("Ran with")).toBeNull();
    expect(screen.queryByText("Router advised")).toBeNull();
  });

  it("renders a run nobody gated as ungated, never as failed", async () => {
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({ gate_status: null, gate_exit_code: null, gate_output: null }),
        NO_TAIL,
        asked,
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    // A NULL `gate_status` means no gate was ever configured. Rendered in red it
    // would be the shell telling somebody their tests broke when they never
    // wrote any. The reading is the pipeline's gate stage — the page says each
    // state once, and this is the once.
    const reading = await screen.findByText("no gate configured");
    const stage = reading.closest("g")!.getAttribute("class");
    expect(stage).toContain("ui-runpipe-off");
    expect(stage).not.toContain("ui-runpipe-danger");
    expect(screen.queryByText(/gate failed/i)).toBeNull();
    // And it does not borrow the passing tone either: nothing measured this.
    expect(screen.queryByText(/gate passed/i)).toBeNull();
    expect(screen.getByTitle("Nothing measured: no gate configured")).toBeDefined();
  });

  it("draws the chain of a run that was continued and opens a leg on click", async () => {
    const legBase = {
      num_turns: 4,
      started_at: null,
      ended_at: null,
      gate_status: null,
      gate_exit_code: null,
    };
    const run = detail({
      id: 5,
      lineage: [
        { ...legBase, id: 4, status: "superseded", ended_because: "context_full", exit_code: 0 },
        { ...legBase, id: 5, status: "completed", ended_because: null, exit_code: 0 },
      ],
      successor_run_id: null,
    });
    daemon.apiFetch.mockImplementation(detailFetch(run, NO_TAIL, []));

    const app = await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText("context full")).toBeDefined();
    const link = screen.getByRole("link", { name: "Open run 4" });
    fireEvent.click(link);
    await waitFor(() => expect(app.router.state.location.pathname).toBe("/runs/4"));
  });

  it("shows what the run is part of as plain text", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({
          part_of: {
            kind: "tree",
            tree_id: "t1",
            tree_title: "Tree A",
            node_id: "n1",
            node_title: "Leaf B",
          },
        }),
        NO_TAIL,
        [],
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    const line = await screen.findByText('Part of tree "Tree A" > node "Leaf B"');
    expect(line.closest("a")).toBeNull();
  });

  it("says nothing about a tree or job for a loose run", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail({ part_of: null }), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });
    await screen.findByText("Details");

    expect(screen.queryByText(/^Part of /)).toBeNull();
  });

  it("keeps a gate that could not run apart from one that failed", async () => {
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ gate_status: "errored", gate_exit_code: 127 }), NO_TAIL, asked),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText("gate not measured")).toBeDefined();
    expect(screen.queryByText("gate failed")).toBeNull();
  });
});

/* --------------------------------------------------------- why it stopped -- */

describe("RunDetail — why it stopped", () => {
  /**
   * The first requirement, and the one the whole block exists to satisfy: this
   * panel and the gate panel above it must not read as the same thing.
   *
   * "Gate" above is a test suite's exit code — a verdict about the CODE. Here,
   * `kind: "gate"` means the run stopped waiting for a person to approve a tool
   * call — a fact about the DAEMON. One word, two mechanisms, and a reader who
   * conflates them concludes their tests failed when nothing ran them.
   */
  it("gives the tool gate a title of its own rather than a second panel called Gate", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({ status: "awaiting_approval" }),
        NO_TAIL,
        [],
        stopReport({
          status: "awaiting_approval",
          kind: "gate",
          summary: "the run is waiting for somebody to approve a tool call",
          gate: {
            tool_name: "Bash",
            action_class: "unrecognized",
            decision: "pending_approval",
            reason: "unrecognized shell commands and code execution require approval",
            classifier_version: 11,
            policy_digest: null,
            tool_input: '{"command":"cargo fmt --all -- --check"}',
            tool_input_truncated: false,
            created_at: "2026-08-30T23:32:15Z",
          },
        }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText("Why it stopped")).toBeDefined();
    // The deterministic gate keeps its own panel and its own name beside this one.
    expect(screen.getByText("Test gate")).toBeDefined();
    expect(screen.getByText(/approve a tool call/)).toBeDefined();
    expect(screen.getByText(/unrecognized shell commands/)).toBeDefined();
  });

  it("still puts the tail first on a live run, with the judge's block at the end", async () => {
    const answer = detailFetch(detail({ status: "running", stdout: null }), NO_TAIL, []);
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path.endsWith("/judge-verdicts") ? [] : answer(path, init),
    );

    await renderApp({ initialPath: "/runs/5" });

    // `RunDetail.tsx` lifts block 3 (the tail) to the top of a live run; the judge's block,
    // appended last, must not have shifted which block that is.
    const tail = (await screen.findByText("Live output")).closest("section") as HTMLElement;
    const facts = screen.getByText("Details").closest("section") as HTMLElement;
    expect(tail.compareDocumentPosition(facts) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  /**
   * Nothing is rendered for a live run except that it is still going.
   *
   * The two kind-specific blocks are asserted ABSENT rather than left unchecked,
   * because a timeout verdict on a run still going would be a statement about a
   * deadline nothing has reached.
   */
  it("tells a live run it has not stopped, and says nothing else about it", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({ status: "running", stdout: null }),
        NO_TAIL,
        [],
        stopReport({
          status: "running",
          kind: "running",
          summary: "the run is still going",
        }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText("the run is still going")).toBeDefined();
    // Scoped to this panel and not to the page. "Exit code" is also a label in
    // the facts panel above, so a bare `queryByText` here asserts something
    // about a block this test is not about — and fails for a reason that has
    // nothing to do with this block.
    const panel = screen.getByText("Why it stopped").closest("section");
    expect(panel).not.toBeNull();
    expect(within(panel as HTMLElement).queryByText(/silence ceiling/)).toBeNull();
    expect(within(panel as HTMLElement).queryByText(/Exit code/)).toBeNull();
  });

  /**
   * It is the difference between an absence and a silence. An empty
   * list is the same shape whether the mode records nothing or the run simply
   * asked for nothing, and only one of those is worth a person's attention.
   */
  it("says a real-mode run records no decisions rather than showing an empty list", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail(),
        NO_TAIL,
        [],
        stopReport({ decisions_recorded: false, leading_up: [] }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByTitle(/no tool gate decisions recorded/)).toBeDefined();
  });

  /**
   * The verdict a person can act on is which ceiling fired, and `silence`
   * is only claimable because the wall clock was nowhere near — which is what
   * the sentence has to convey, in minutes, without ever naming a `wall`
   * verdict the daemon cannot support.
   */
  it("reads a timeout as the silence it was, against a wall clock that was nowhere near", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(
        detail({ status: "timed_out" }),
        NO_TAIL,
        [],
        stopReport({
          status: "timed_out",
          kind: "timeout",
          summary: "the run timed out",
          timeout: {
            elapsed_seconds: 1923,
            wall_ceiling_seconds: 7200,
            silence_ceiling_seconds: 1800,
            measured_from: "created_at",
            verdict: "silence",
          },
          leading_up: [],
        }),
      ),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText(/32 minutes, silence ceiling 30 minutes/)).toBeDefined();
    expect(screen.getByText(/wall clock 120 minutes/)).toBeDefined();
    expect(screen.getByText(/went quiet/)).toBeDefined();
  });

  /**
   * The critique merged the two panels so a failed run reads top to bottom in one place. The two
   * names survive as sub-headings, which is what keeps the test gate and the tool gate apart.
   */
  it("keeps the test gate and the stop reason as two sub-sections of one panel", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ status: "awaiting_approval" }), NO_TAIL, [], stopReport({ status: "awaiting_approval", kind: "gate" })),
    );

    await renderApp({ initialPath: "/runs/5" });

    const stopped = (await screen.findByText("Why it stopped")).closest("section") as HTMLElement;
    const gate = screen.getByText("Test gate").closest("section") as HTMLElement;
    expect(stopped).not.toBe(gate);
    const panel = screen.getByRole("heading", { level: 2, name: "How it ended" }).closest("section") as HTMLElement;
    expect(panel.contains(stopped)).toBe(true);
    expect(panel.contains(gate)).toBe(true);
    expect(screen.getAllByRole("heading", { name: "How it ended" })).toHaveLength(1);
  });

  /**
   * The block explains something already on the page, so a daemon that will not
   * answer this one route must cost a reader nothing. An error strip here would
   * be a second failure report about a page that rendered fine.
   */
  it("stays silent when the report cannot be had, rather than reporting its own failure", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    // The page itself is there.
    expect(await screen.findByText("Test gate")).toBeDefined();
    expect(screen.queryByText("Why it stopped")).toBeNull();
  });
});

/* ----------------------------------------------------------------- tail -- */

describe("RunDetail — the live tail", () => {
  it("advances by the daemon's byte cursor, not by the length of the string", async () => {
    // "olá " is four JavaScript characters and FIVE bytes. A shell that measured
    // the received string would ask for `since=4` and redraw a character it had
    // already shown — and would keep drifting from there.
    const chunks: Record<number, RunTailChunk> = {
      0: { text: "olá ", next: 5, live: true },
      5: { text: "mundo", next: 10, live: true },
      10: { text: "", next: 10, live: true },
    };
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ status: "running", stdout: null }), (since) => chunks[since], asked),
    );

    const { queryClient } = await renderApp({ initialPath: "/runs/5" });
    expect(await screen.findByText(/olá/)).toBeDefined();
    // A scrolling box a keyboard can reach and a screen reader can name.
    expect(screen.getByRole("log", { name: "Live output" }).getAttribute("tabindex")).toBe("0");
    expect(asked[0]).toBe("/runs/5/tail?since=0");

    await act(async () => {
      await queryClient.refetchQueries({ queryKey: keys.runs.tail(5) });
    });

    // Appended, not replaced — and asked for from the offset the daemon gave.
    expect(await screen.findByText(/olá mundo/)).toBeDefined();
    expect(asked).toContain("/runs/5/tail?since=5");
    expect(asked).not.toContain("/runs/5/tail?since=4");
  });

  it("reads a 204 as recorded, which is where the output is rather than an error", async () => {
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(detailFetch(detail({ stdout: "all done" }), NO_TAIL, asked));

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText(/Recorded/)).toBeDefined();
    // The output is not missing — it is in `runs.stdout`. A retry would achieve
    // nothing, so nothing on screen offers one.
    expect(screen.queryByText(/unreachable/)).toBeNull();
  });

  it("says the tail is unreachable when the read itself failed", async () => {
    const asked: string[] = [];
    const answer = detailFetch(detail({ status: "running" }), NO_TAIL, asked);
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (path.startsWith("/runs/5/tail")) {
        throw new ApiUnavailable("transport", "the daemon did not answer");
      }
      return await answer(path, init);
    });

    await renderApp({ initialPath: "/runs/5" });

    // A read that failed says nothing at all about where the output is, which is
    // the opposite of what the 204 above says. Collapsing them would either hide
    // an outage or invent one.
    expect(await screen.findByText(/Could not read the live tail/)).toBeDefined();
    expect(screen.queryByText(/^recorded/)).toBeNull();
  });
});

/* ------------------------------------------------------------- steering -- */

describe("RunDetail — steering", () => {
  it("shows no composer at all for a run that never opted in", async () => {
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ status: "running", steerable: false }), NO_TAIL, asked),
    );

    await renderApp({ initialPath: "/runs/5" });
    await screen.findByRole("heading", { level: 1, name: "Run 5" });

    // Absent, not disabled. `steerable` is decided when the run is created and
    // never after, so nothing a person could do here would make this run listen
    // — a greyed-out box would be an invitation to keep trying.
    expect(screen.queryByText("Speak to this run")).toBeNull();
    expect(screen.queryByLabelText("Say something to this run")).toBeNull();
    expect(screen.queryByRole("button", { name: "Send turn" })).toBeNull();
    expect(screen.queryByRole("button", { name: /End the turns/ })).toBeNull();
  });

  it("offers a finished run only a way to close its turns, not a box to type in", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ status: "completed", steerable: true }), NO_TAIL, []),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByRole("button", { name: /End the turns/ })).toBeDefined();
    expect(screen.queryByLabelText("Say something to this run")).toBeNull();
    expect(screen.queryByRole("button", { name: "Send turn" })).toBeNull();
  });

  it("gives a run that did opt in a composer and a way to close its turns", async () => {
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ status: "running", steerable: true }), NO_TAIL, asked),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByLabelText("Say something to this run")).toBeDefined();
    // Without this control a steerable run can only end by going quiet long
    // enough to trip the progress deadline, and is then recorded `timed_out` —
    // a failure status, for having waited.
    expect(screen.getByRole("button", { name: /End the turns/ })).toBeDefined();
  });
});

/* -------------------------------------------------------------- handoff -- */

describe("RunDetail — the outcome strip", () => {
  it("says the run's exit code once, and a missing one as missing", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail({ exit_code: 2 }), NO_TAIL, [], stopReport({ exit_code: 2 })));

    await renderApp({ initialPath: "/runs/5" });

    const strip = await screen.findByLabelText("Outcome");
    expect(strip.textContent).toContain("Exit code 2");
    // Not again in the facts or in the stop explanation.
    await screen.findByText("Why it stopped");
    expect(screen.getAllByText(/Exit code 2/)).toHaveLength(1);
  });

  it("does not turn a missing exit code into a zero", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail({ exit_code: null }), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    expect((await screen.findByLabelText("Outcome")).textContent).toContain("No exit code recorded");
  });
});

describe("RunDetail — the handoff", () => {
  it("links the successor a context handoff created", async () => {
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ context_fill: 165_000, successor_run_id: 6 }), NO_TAIL, asked),
    );

    await renderApp({ initialPath: "/runs/5" });

    // `successor_run_id` is in the núcleo and was absent from the old shell's
    // type, so a run that ran out of context and continued elsewhere looked like
    // a run that simply stopped.
    expect(await screen.findByRole("link", { name: "Run 6 continued it" })).toBeDefined();
    // And the meter says the run was past the point where the daemon splits it.
    expect(screen.getByText(/at the handoff mark/)).toBeDefined();
  });
});

describe("RunDetail — absent readings", () => {
  it("draws a run whose cost and context the daemon never sent", async () => {
    const run = detail();
    delete (run as { cost_usd?: unknown }).cost_usd;
    delete (run as { context_fill?: unknown }).context_fill;
    const asked: string[] = [];
    daemon.apiFetch.mockImplementation(detailFetch(run, NO_TAIL, asked, stopReport()));

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByText("cost not recorded")).toBeDefined();
    expect(screen.getByText("context fill not reported")).toBeDefined();
  });
});

describe("RunDetail headline", () => {
  it("a terminal run's headline says where it ran and leaves the state to the badge", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail({ status: "completed", project_id: "alpha" }), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    const heading = await screen.findByText("ran in alpha");
    expect(heading.textContent).toBe("ran in alpha");
    expect(screen.getAllByText("completed").length).toBeGreaterThan(0);
    expect(heading.textContent).not.toContain("completed");
  });

  it("keeps terminal state out of a timed-out headline", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail({ status: "timed_out" }), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    const heading = await screen.findByText("ran in alpha");
    expect(heading.textContent).not.toMatch(/ended /);
    expect(heading.textContent).not.toContain("timed out");
  });
});

/* ------------------------------------------------------- what it cost us -- */

describe("RunDetail — the prompt budget", () => {
  it("shows what the daemon wrote and what it did not", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ authored_prompt_estimate: 10_500, cli_own_estimate: 18_700 }), NO_TAIL, []),
    );

    await renderApp({ initialPath: "/runs/5" });

    // Both readings, both labelled `estimate` and neither labelled `tokens` —
    // it is four characters to the token and there is no tokenizer in this
    // product to make it anything better.
    expect(await screen.findByText(/10,500 estimate: what we wrote/)).toBeDefined();
    expect(screen.getByText(/18,700 estimate: the CLI's own/)).toBeDefined();
  });

  it("names the rest unknown when the run reported no tokens", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ authored_prompt_estimate: 10_500, cli_own_estimate: null }), NO_TAIL, []),
    );

    await renderApp({ initialPath: "/runs/5" });

    // A residual of zero would read as *the CLI added nothing*, which is the
    // opposite of the truth about a run that simply never reported its usage.
    expect(await screen.findByText(/10,500 estimate: what we wrote/)).toBeDefined();
    expect(screen.getByText("the rest is unknown")).toBeDefined();
    expect(screen.queryByText(/estimate: the CLI's own/)).toBeNull();
  });

  it("says nothing was recorded for a run whose prompt it did not write", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ authored_prompt_estimate: null, cli_own_estimate: null }), NO_TAIL, []),
    );

    await renderApp({ initialPath: "/runs/5" });

    expect(await screen.findByTitle("This run did not record what went into its prompt")).toBeDefined();
    expect(screen.queryByText(/estimate: what we wrote/)).toBeNull();
  });
});


describe("RunDetail - a chat turn", () => {
  it("links a chat turn to its conversation", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail({ chat_id: "c-9" }), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    const link = await screen.findByRole("link", { name: "See the conversation" });
    expect(link.getAttribute("href")).toBe("/chats/c-9");
  });

  it("draws no conversation link for a run outside one", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });

    await screen.findByText("Details");
    expect(screen.queryByRole("link", { name: "See the conversation" })).toBeNull();
  });
});

/* ---------------------------------------------------------------- ?tab= -- */

describe("RunDetail — ?tab=", () => {
  it("keeps the four known sections and drops anything else", async () => {
    const { validateRunSearch, RUN_TAB_VALUES } = await import("./RunDetail");
    for (const tab of ["gate", "steps", "output", "diff"]) {
      expect(validateRunSearch({ tab })).toEqual({ tab });
    }
    expect(RUN_TAB_VALUES).toEqual(["gate", "steps", "output", "diff"]);
    expect(validateRunSearch({ tab: "nope" })).toEqual({});
    expect(validateRunSearch({ tab: 3 })).toEqual({});
    expect(validateRunSearch({ tab: ["gate"] })).toEqual({});
    expect(validateRunSearch({})).toEqual({});
  });

  it("finds a section by aria-label, or by the heading above it", async () => {
    const { findRunSection } = await import("./RunDetail");
    const root = document.createElement("div");
    root.innerHTML =
      '<section id="a" aria-label="Live output"></section><section id="b"><h3> Test gate </h3></section>';
    expect(findRunSection("Live output", root)?.id).toBe("a");
    expect(findRunSection("Test gate", root)?.id).toBe("b");
    expect(findRunSection("Diff", root)).toBeNull();
  });

  it("scrolls to and focuses the gate for ?tab=gate", async () => {
    const scroll = vi.fn();
    Element.prototype.scrollIntoView = scroll;
    daemon.apiFetch.mockImplementation(
      detailFetch(detail({ gate_status: "failed", gate_exit_code: 1, gate_output: "boom" }), NO_TAIL, []),
    );

    await renderApp({ initialPath: "/runs/5?tab=gate" });

    const heading = await screen.findByRole("heading", { name: "Test gate" });
    const section = heading.closest("section") as HTMLElement;
    await waitFor(() => expect(document.activeElement).toBe(section));
    expect(scroll).toHaveBeenCalled();
  });

  it("waits for 'Why it stopped' to render, then focuses it for ?tab=steps", async () => {
    Element.prototype.scrollIntoView = vi.fn();
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], stopReport()));

    await renderApp({ initialPath: "/runs/5?tab=steps" });

    const heading = await screen.findByRole("heading", { name: "Why it stopped" });
    const section = heading.closest("section") as HTMLElement;
    await waitFor(() => expect(document.activeElement).toBe(section));
  });

  it("scrolls to and focuses the Diff section for ?tab=diff", async () => {
    const scroll = vi.fn();
    Element.prototype.scrollIntoView = scroll;
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5?tab=diff" });

    const heading = await screen.findByRole("heading", { name: "Diff" });
    const section = heading.closest("section") as HTMLElement;
    await waitFor(() => expect(document.activeElement).toBe(section));
    expect(scroll).toHaveBeenCalled();
  });
});

/* ------------------------------------------------------------------ diff -- */

const PATCH = [
  "--- a/src/a.ts",
  "+++ b/src/a.ts",
  "@@ -1,2 +1,2 @@",
  "-old line",
  "+new line",
  " same",
].join("\n");

async function diffSection(): Promise<HTMLElement> {
  const heading = await screen.findByRole("heading", { name: "Diff" });
  return heading.closest("section") as HTMLElement;
}

describe("RunDetail — the diff", () => {
  const files: RunDiff["files"] = [
    { path: "src/a.ts", added: 3, removed: 1, status: "modified" },
    { path: "src/b.ts", added: 9, removed: 0, status: "added" },
  ];

  it("lists the files with +/− and shows the first one's diff", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockResolvedValue(diffText(PATCH));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();

    const first = await within(section).findByRole("button", { name: /src\/a\.ts/ });
    expect(first.getAttribute("aria-current")).toBe("true");
    expect(first.textContent).toContain("+3");
    expect(first.textContent).toContain("−1");
    const second = within(section).getByRole("button", { name: /src\/b\.ts/ });
    expect(second.textContent).toContain("added");
    expect(first.textContent).not.toContain("modified");

    await within(section).findByLabelText("Diff of src/a.ts");
    expect(daemon.apiStream).toHaveBeenCalledWith("/runs/5/diff/file?path=src%2Fa.ts");
  });

  it("tints + and − lines, and leaves the file headers alone", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockResolvedValue(diffText(PATCH));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();
    const block = await within(section).findByLabelText("Diff of src/a.ts");

    expect(within(block).getByText("+new line").className).toContain("runs-diff-line-add");
    expect(within(block).getByText("-old line").className).toContain("runs-diff-line-del");
    expect(within(block).getByText("+++ b/src/a.ts").className).not.toContain("runs-diff-line-add");
    expect(within(block).getByText("--- a/src/a.ts").className).not.toContain("runs-diff-line-del");
    expect(block.querySelector("textarea, [contenteditable]")).toBeNull();
  });

  it("replaces the diff when another file is picked, and never expands anything", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockImplementation(async (path: string) =>
      diffText(path.includes("b.ts") ? "+only in b" : PATCH),
    );

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();
    await within(section).findByLabelText("Diff of src/a.ts");

    fireEvent.click(within(section).getByRole("button", { name: /src\/b\.ts/ }));

    await within(section).findByLabelText("Diff of src/b.ts");
    await waitFor(() => expect(section.querySelectorAll(".runs-diff-block")).toHaveLength(1));
    expect(within(section).queryByText("+new line")).toBeNull();
    expect(within(section).getByText("+only in b")).toBeTruthy();
    expect(section.querySelector("details, [aria-expanded], .ui-disclosure")).toBeNull();
  });

  it("asks for a file only once it is selected", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockResolvedValue(diffText(PATCH));

    await renderApp({ initialPath: "/runs/5" });
    await diffSection();
    await screen.findByLabelText("Diff of src/a.ts");

    const paths = daemon.apiStream.mock.calls.map((call) => call[0]);
    expect(paths).toEqual(["/runs/5/diff/file?path=src%2Fa.ts"]);
  });

  it("moves the selection with the arrow keys", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockResolvedValue(diffText(PATCH));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();
    const first = await within(section).findByRole("button", { name: /src\/a\.ts/ });
    const second = within(section).getByRole("button", { name: /src\/b\.ts/ });

    first.focus();
    fireEvent.keyDown(first, { key: "ArrowDown" });
    await waitFor(() => expect(second.getAttribute("aria-current")).toBe("true"));
    expect(document.activeElement).toBe(second);

    fireEvent.keyDown(second, { key: "ArrowUp" });
    await waitFor(() => expect(first.getAttribute("aria-current")).toBe("true"));
    expect(document.activeElement).toBe(first);
  });

  it("says so when nothing changed", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, []));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();

    await within(section).findByText("No changes");
    expect(daemon.apiStream).not.toHaveBeenCalled();
  });

  it("notes a list cut at 200 files and a diff cut at 256 KB", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files, true)),
    );
    daemon.apiStream.mockResolvedValue(diffText(`${PATCH}\n… truncated`, true));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();

    await within(section).findByText("Showing first 200 files");
    await within(section).findByText("Truncated at 256 KB");
  });

  it("does not note a cut that did not happen", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockResolvedValue(diffText(PATCH));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();
    await within(section).findByLabelText("Diff of src/a.ts");

    expect(within(section).queryByText("Showing first 200 files")).toBeNull();
    expect(within(section).queryByText("Truncated at 256 KB")).toBeNull();
  });

  it("says the diff could not be loaded when the list fails", async () => {
    daemon.apiFetch.mockImplementation(
      detailFetch(detail(), NO_TAIL, [], undefined, undefined, new Error("boom")),
    );

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();

    await within(section).findByText("Couldn't load the diff");
  });

  it("says the diff could not be loaded when one file fails, and keeps the list", async () => {
    daemon.apiFetch.mockImplementation(detailFetch(detail(), NO_TAIL, [], undefined, undefined, diffList(files)));
    daemon.apiStream.mockRejectedValue(new Error("boom"));

    await renderApp({ initialPath: "/runs/5" });
    const section = await diffSection();

    await within(section).findByText("Couldn't load the diff");
    expect(within(section).getByRole("button", { name: /src\/b\.ts/ })).toBeTruthy();
  });
});
