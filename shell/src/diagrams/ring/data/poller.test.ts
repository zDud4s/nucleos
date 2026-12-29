import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { iso, journal, NOW, run, tree, unit } from "./fixtures";
import type { RingIo } from "./contract";
import { RingPoller } from "./poller";
import { plainPath } from "./time";
import type { RawJournalTree, RawRun, RawTree, RawUnit } from "./raw";

const world = () => ({
  queue: [] as RawUnit[],
  runs: [] as RawRun[],
  journal: [journal("alpha")] as RawJournalTree[],
  trees: { alpha: tree() } as Record<string, RawTree>,
  down: false,
  journalDown: false,
  specs: [] as { path: string; title: string }[],
  /** The answers of the latest-of-all check read and of one worktree's. */
  latest: [] as RawUnit[],
  own: [] as RawUnit[],
  hold: false,
});

function setup({ hold = false } = {}) {
  const w = { ...world(), hold };
  const waiting: (() => void)[] = [];
  const release = () => {
    w.hold = false;
    for (const go of waiting.splice(0)) go();
  };
  const calls: string[] = [];
  const clock = () => Date.now() / 1000;
  const read = async <T>(name: string, data: T) => {
    calls.push(name);
    if (w.down) throw new Error("down");
    return { data, at: clock() };
  };
  const io: RingIo = {
    queue: () => read("queue", w.queue),
    runs: () => read("runs", w.runs),
    history: async (worktree) => {
      if (worktree && w.hold) await new Promise<void>((go) => waiting.push(go));
      const mine = w.own.filter((u) => plainPath(u.worktree!) === plainPath(worktree ?? ""));
      return read("history", worktree ? mine : w.latest);
    },
    specs: () => read("specs", w.specs),
    journal: async () => {
      const answer = await read("journal", w.journal);
      if (w.journalDown) throw new Error("no answer");
      return answer;
    },
    tree: async (id) => {
      const answer = await read(`tree ${id}`, w.trees[id]);
      if (!answer.data) throw new Error("HTTP 404");
      return answer;
    },
    run: (id) => read(`run ${id}`, w.runs.find((r) => String(r.id) === id)!),
  };
  const poller = new RingPoller(io, clock);
  const count = (name: string) => calls.filter((c) => c === name).length;
  return { w, calls, count, poller, release };
}

const wait = (s: number) => vi.advanceTimersByTimeAsync(s * 1000);

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(NOW * 1000);
});
afterEach(() => vi.useRealTimers());

describe("poller", () => {
  it("reads checks, runs and the journal at their own cadences, and nothing once stopped", async () => {
    const { calls, count, poller } = setup();
    const stop = poller.start();
    await wait(60);
    expect(count("queue")).toBeGreaterThanOrEqual(22);
    expect(count("queue")).toBeLessThanOrEqual(25);
    expect(count("runs")).toBeGreaterThanOrEqual(11);
    expect(count("runs")).toBeLessThanOrEqual(13);
    expect(count("journal")).toBeLessThanOrEqual(2);
    expect(poller.getFeed()?.data?.metro.trees.map((t) => t.id)).toEqual(["alpha"]);
    stop();
    const before = calls.length;
    await wait(120);
    expect(calls.length).toBe(before);
  });

  it("reads a new tree as soon as one of its runs shows, and never shows the run on master", async () => {
    const { w, count, poller } = setup();
    poller.start();
    await wait(6);
    w.trees.newborn = tree({ root_node_id: "n-new", created_at: iso(0), manifest: { branches: { root: { state: "building", node_id: "n-new" } } } });
    w.runs = [run(9, { kind: "tree", tree_id: "newborn", node_id: "n-new" }, 1)];
    const places: string[] = [];
    poller.subscribe(() => places.push(...(poller.getFeed()?.data?.agents.spans.map((s) => s.place) ?? [])));
    await wait(8);
    expect(count("tree newborn")).toBeGreaterThanOrEqual(1);
    expect(places).toContain("newborn");
    expect(places).not.toContain("p");
  });

  it("holds an unlinked check back until a later journal read does not name it", async () => {
    const { w, poller } = setup();
    poller.start();
    await wait(6);
    w.queue = [unit({ worktree: "C:/w/mine" })];
    await wait(3);
    expect(poller.getFeed()?.data?.agents.spans).toEqual([]);
    await wait(30);
    expect(poller.getFeed()?.data?.agents.spans.map((s) => s.where)).toEqual(["Other"]);
  });

  it("ages the picture and says down when the daemon goes away", async () => {
    const { w, poller } = setup();
    poller.start();
    await wait(10);
    expect(poller.getFeed()).toMatchObject({ down: false });
    w.down = true;
    await wait(40);
    const feed = poller.getFeed()!;
    expect(feed.down).toBe(true);
    expect(feed.age).toBeGreaterThan(30);
    expect(feed.sources.checks.error).toBe("down");
  });

  it.each([false, true])("gives up on a hinted tree when the hint expires (journal gone: %s)", async (journalGone) => {
    const { w, count, poller } = setup();
    poller.start();
    await wait(6);
    w.runs = [run(9, { kind: "tree", tree_id: "ghost", node_id: "n-ghost" }, 1)];
    const errors = new Set<string>();
    poller.subscribe(() => {
      for (const [name, s] of Object.entries(poller.getFeed()?.sources ?? {})) if (s.error && name !== "trees") errors.add(name);
    });
    await wait(20);
    w.journalDown = journalGone;
    expect(count("tree ghost")).toBeGreaterThanOrEqual(3);
    await wait(90);
    const asked = count("tree ghost");
    await wait(60);
    expect(count("tree ghost")).toBe(asked);
    expect([...errors]).toEqual([]);
  });

  it("keeps asking for a listed tree that fails, and says so", async () => {
    const { w, count, poller } = setup();
    w.journal = [journal("beta")];
    poller.start();
    await wait(30);
    const early = count("tree beta");
    expect(early).toBeGreaterThanOrEqual(5);
    expect(poller.getFeed()?.sources["tree detail"].error).toBe("HTTP 404");
    await wait(120);
    expect(count("tree beta")).toBeGreaterThan(early);
  });
});

describe("poller and what it cannot read", () => {
  const ghost = { kind: "tree", tree_id: "ghost", node_id: "n-ghost" };
  const spans = (poller: RingPoller) => poller.getFeed()?.data?.agents.spans.map((s) => s.where) ?? [];

  it("places a check already running at the start without waiting for a hinted tree nobody can read", async () => {
    const { w, poller } = setup();
    w.queue = [unit({ worktree: "C:/w/mine" })];
    w.runs = [run(9, ghost)];
    poller.start();
    await wait(9);
    expect(spans(poller)).toContain("Other");
  });

  it("stops asking for a hinted tree that is not there, and reads it once the journal lists it", async () => {
    const { w, count, poller } = setup();
    w.runs = [run(9, ghost)];
    poller.start();
    await wait(30);
    w.runs = [run(9, ghost), run(10, ghost), run(11, ghost)];
    await wait(100);
    expect(count("tree ghost")).toBe(3);
    w.trees.ghost = tree();
    w.journal = [...w.journal, journal("ghost")];
    await wait(70);
    expect(poller.getFeed()?.data?.metro.trees.map((t) => t.id)).toContain("ghost");
  });
});

describe("poller and a tree's older checks", () => {
  const parser = "\\\\?\\C:\\w\\alpha-parser";
  const done = (id: number, from: number, to: number) =>
    unit({ unit: id, status: "passed", worktree: parser, started_at: iso(from), finished_at: iso(to) });
  const world = () => {
    const made = setup({ hold: true });
    made.w.latest = [done(2, 600, 500)];
    made.w.own = [done(1, 2900, 2500), done(2, 600, 500)];
    made.w.journal = [
      journal("alpha", {
        journal: [
          { at: iso(3000), kind: "branch_started" },
          { at: iso(3000), kind: "run_opened", payload: { run_id: 1 } },
          { at: iso(2900), kind: "run_closed", payload: { run_id: 1 } },
        ],
      }),
    ];
    return made;
  };
  const parserOf = (poller: RingPoller) => poller.getFeed()?.data?.metro.trees[0]?.kids.find((k) => k.key === "parser");

  it("reads a worktree's own checks even when the latest of all already named it", async () => {
    const { w, poller } = world();
    w.hold = false;
    // The latest-of-all read answers before any tree is known, as it does on a real daemon.
    w.journalDown = true;
    poller.start();
    await wait(3);
    w.journalDown = false;
    await wait(20);
    expect(parserOf(poller)?.segs.filter((s) => s[2] === "T")).toHaveLength(2);
    expect(poller.getFeed()?.data?.metro.trees[0]?.partial).toBeUndefined();
  });

  it("says no age and draws no wait it cannot know until those checks are in", async () => {
    const { poller, release } = world();
    poller.start();
    await wait(20);
    const alpha = poller.getFeed()?.data?.metro.trees[0];
    expect(alpha?.partial).toBe(true);
    expect(alpha?.text).toBe("");
    expect(parserOf(poller)?.text).toBe("");
    expect(parserOf(poller)?.segs.map((s) => s[2])).not.toContain("W");
    release();
    await wait(20);
    expect(poller.getFeed()?.data?.metro.trees[0]?.text).toBe("Last step 8m ago");
  });
});

describe("poller and spec titles", () => {
  it("names a tree after its spec's title, read now and then, and draws without it", async () => {
    const { w, count, poller } = setup();
    w.trees.alpha = tree({ title: "Finish spec 2026-01-02-lamp-design" });
    poller.start();
    await wait(10);
    expect(poller.getFeed()?.data?.metro.trees[0]?.name).toBe("Lamp");
    w.specs = [{ path: "C:\\s\\2026-01-02-lamp-design.md", title: "The lamp room — desenho" }];
    await wait(400);
    expect(poller.getFeed()?.data?.metro.trees[0]?.name).toBe("The lamp room");
    expect(count("specs")).toBe(2);
  });
});
