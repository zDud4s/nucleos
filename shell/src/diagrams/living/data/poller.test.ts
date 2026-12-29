import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { compose as composeRing } from "../../ring/data/compose";
import { iso, journal, NOW, state } from "../../ring/data/fixtures";
import type { RingFeed } from "../../ring/types";
import type { FleetHandlers, LivingIo } from "./io";
import { LivingPoller, type RingSide } from "./poller";
import type { LivingRunRow } from "./raw";

function setup() {
  const w = {
    rows: [{ id: 5, status: "running", created_at: iso(30), prompt_excerpt: "Paint the lighthouse" }] as LivingRunRow[],
    ring: null as RingFeed | null,
    slow: 0,
    finished: ["old"],
    gone: [] as string[],
  };
  const calls: string[] = [];
  let fleet: FleetHandlers | null = null;
  const later = <T>(name: string, data: T) => {
    calls.push(name);
    return new Promise<T>((resolve) => setTimeout(() => resolve(data), w.slow));
  };
  const io: LivingIo = {
    projects: () => later("projects", ["lantern"]),
    runs: () => later("runs", w.rows),
    run: (id) => later(`run ${id}`, { part_of: { node_title: "Lamp room" }, lineage: [] }),
    tree: (id) =>
      later(`tree ${id}`, { project_id: "lantern" }).then((answer) => {
        if (w.gone.includes(id)) throw new Error("HTTP 404");
        return answer;
      }),
    fleet: (handlers) => {
      fleet = handlers;
      calls.push("fleet on");
      return () => {
        fleet = null;
        calls.push("fleet off");
      };
    },
  };
  const ringListeners = new Set<() => void>();
  const ring: RingSide = {
    getFeed: () => w.ring,
    subscribe: (cb) => {
      ringListeners.add(cb);
      return () => void ringListeners.delete(cb);
    },
    journalRows: () => w.finished.map((id) => ({ ...journal(id), state: "finished", created_at: iso(5000) })),
    projectOf: () => null,
  };
  const poller = new LivingPoller(io, ring, () => Date.now() / 1000);
  const count = (name: string) => calls.filter((c) => c === name).length;
  const drawn = () => {
    w.ring = { v: "1", now: NOW, age: 1, down: false, fixture: false, sources: {}, data: composeRing(state({ journal: [], trees: {} }), {}, NOW) };
    for (const cb of ringListeners) cb();
  };
  return { w, calls, count, poller, drawn, fleet: () => fleet };
}

const wait = (s: number) => vi.advanceTimersByTimeAsync(s * 1000);

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(NOW * 1000);
});
afterEach(() => vi.useRealTimers());

describe("living poller", () => {
  it("shows projects and agents before the trees, then names them from their details", async () => {
    const { poller, drawn, count } = setup();
    poller.start();
    await wait(2);
    expect(poller.getFeed().age).toBeNull();
    expect(poller.getFeed().data?.top.map((x) => x.name)).toEqual(["Lamp room"]);
    drawn();
    await wait(5);
    expect(poller.getFeed().age).toBe(1);
    expect(count("run 5")).toBe(1);
    expect(count("tree old")).toBe(1);
  });

  it("asks a turn's finished trees at once, four of them, and a gone one only once", async () => {
    const { w, poller, drawn, count, calls } = setup();
    w.rows = [];
    w.finished = ["a", "b", "c", "d", "e", "f"];
    w.gone = ["a"];
    w.slow = 500;
    drawn();
    poller.start();
    await wait(0.1);
    expect(calls.filter((c) => c.startsWith("tree "))).toHaveLength(4);
    await wait(10);
    for (const id of w.finished) expect(count(`tree ${id}`)).toBe(1);
  });

  it("keeps the same feed while nothing changes", async () => {
    const { poller } = setup();
    poller.start();
    await wait(5);
    const feed = poller.getFeed();
    await wait(20);
    expect(poller.getFeed()).toBe(feed);
  });

  it("never has two reads of one kind out, and reads nothing once stopped", async () => {
    const { w, poller, count, calls } = setup();
    w.slow = 10_000;
    const stop = poller.start();
    await wait(9);
    expect([count("runs"), count("projects")]).toEqual([1, 1]);
    stop();
    expect(count("fleet off")).toBe(1);
    const before = calls.length;
    await wait(120);
    expect(calls.length).toBe(before);
  });

  it("says why the sessions are not being followed until they are again", async () => {
    const { poller, fleet } = setup();
    poller.start();
    await wait(2);
    fleet()!.onError("HTTP 500");
    expect(poller.getFeed().sources.sessions).toEqual({ age: null, error: "HTTP 500" });
    fleet()!.onEvent({ t: "snapshot", nodes: [], metrics: [], lines: {} });
    expect(poller.getFeed().sources.sessions).toBeUndefined();
  });
});
