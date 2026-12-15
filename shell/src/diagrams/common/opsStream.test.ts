// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { startOpsStream } from "./opsStream";
import type { OpsConnection, OpsEvent } from "./opsTypes";

// `opsStream.ts` imports the real `openStream`, which imports the Tauri bridge; every test injects its own.
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const enc = new TextEncoder();
const line = (...rows: unknown[]) => rows.map((r) => `${JSON.stringify(r)}\n`).join("");
const snapshotRow = (seq = 1) => ({ t: "snapshot", seq, stages: [] });
const transitionRow = (seq: number) => ({ t: "transition", seq, entity_kind: "task", id: "a", to: "running", at: "2026-12-14T10:00:00Z" });

function pipe() {
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const stream = new ReadableStream<Uint8Array>({ start: (c) => void (controller = c) });
  return { stream, send: (text: string) => controller.enqueue(enc.encode(text)), close: () => controller.close() };
}

function setup(opens: Array<() => Promise<ReadableStream<Uint8Array>>>, verdict?: (e: OpsEvent) => void | "resync") {
  const events: OpsEvent[] = [];
  const states: OpsConnection[] = [];
  const signals: AbortSignal[] = [];
  const paths: string[] = [];
  let calls = 0;
  const open = vi.fn(async (path: string, signal: AbortSignal) => {
    paths.push(path);
    signals.push(signal);
    return await opens[Math.min(calls++, opens.length - 1)]();
  });
  const stop = startOpsStream(
    {
      onEvent: (e) => {
        events.push(e);
        return verdict?.(e);
      },
      onState: (s) => states.push(s),
    },
    open,
  );
  return { events, states, signals, paths, open, stop };
}

const flush = () => vi.advanceTimersByTimeAsync(0);

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

describe("startOpsStream", () => {
  it("opens /ops/live and reports live on the first snapshot, reading events split across chunks", async () => {
    const p = pipe();
    const { events, states, paths } = setup([async () => p.stream]);
    await flush();
    expect(paths).toEqual(["/ops/live"]);
    const body = line(snapshotRow(4), transitionRow(5), { t: "heartbeat" });
    p.send(body.slice(0, 15));
    await flush();
    expect(events).toEqual([]);
    p.send(body.slice(15));
    await flush();
    expect(events.map((e) => e.t)).toEqual(["snapshot", "transition", "heartbeat"]);
    expect(states).toEqual(["connecting", "live"]);
  });

  it("skips lines it does not understand", async () => {
    const p = pipe();
    const { events } = setup([async () => p.stream]);
    await flush();
    p.send(`garbage\n${line({ t: "mystery" }, snapshotRow())}`);
    await flush();
    expect(events.map((e) => e.t)).toEqual(["snapshot"]);
  });

  it("reconnects with a growing backoff: 1 s, then 2 s", async () => {
    const { open, states } = setup([
      async () => Promise.reject(new Error("down")),
      async () => Promise.reject(new Error("down")),
      async () => new ReadableStream<Uint8Array>(),
    ]);
    await flush();
    expect(states).toEqual(["connecting", "reconnecting"]);
    await vi.advanceTimersByTimeAsync(999);
    expect(open).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(open).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1999);
    expect(open).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(open).toHaveBeenCalledTimes(3);
  });

  it("resets the backoff on a snapshot, not on connect", async () => {
    const first = pipe();
    const { open } = setup([async () => Promise.reject(new Error("down")), async () => first.stream, async () => new ReadableStream<Uint8Array>()]);
    await vi.advanceTimersByTimeAsync(1000);
    first.send(line(snapshotRow()));
    await flush();
    first.close();
    await flush();
    expect(open).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1000);
    expect(open).toHaveBeenCalledTimes(3);
  });

  it("a resync event drops the connection and reconnects; the next first event is a snapshot", async () => {
    const first = pipe();
    const second = pipe();
    const { open, events, signals, states } = setup([async () => first.stream, async () => second.stream]);
    await flush();
    first.send(line(snapshotRow(1), { t: "resync", seq: 1 }, transitionRow(2)));
    await flush();
    expect(events.map((e) => e.t)).toEqual(["snapshot", "resync"]); // nothing after resync is read
    expect(signals[0].aborted).toBe(true);
    expect(states[states.length - 1]).toBe("reconnecting");
    await vi.advanceTimersByTimeAsync(1000);
    expect(open).toHaveBeenCalledTimes(2);
    second.send(line(snapshotRow(9)));
    await flush();
    expect(events.map((e) => e.t)).toEqual(["snapshot", "resync", "snapshot"]);
  });

  it("a handler answering \"resync\" does the same", async () => {
    const p = pipe();
    const { open, signals } = setup([async () => p.stream, async () => new ReadableStream<Uint8Array>()], (e) => (e.t === "transition" ? "resync" : undefined));
    await flush();
    p.send(line(snapshotRow(), transitionRow(2)));
    await flush();
    expect(signals[0].aborted).toBe(true);
    await vi.advanceTimersByTimeAsync(1000);
    expect(open).toHaveBeenCalledTimes(2);
  });

  it("treats 30 s without any byte as dead and reconnects", async () => {
    const quiet = pipe();
    const { open, signals } = setup([async () => quiet.stream, async () => new ReadableStream<Uint8Array>()]);
    await flush();
    await vi.advanceTimersByTimeAsync(29_999);
    expect(signals[0].aborted).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(signals[0].aborted).toBe(true);
    await vi.advanceTimersByTimeAsync(1000);
    expect(open).toHaveBeenCalledTimes(2);
  });

  it("a heartbeat restarts the silence clock", async () => {
    const p = pipe();
    const { signals } = setup([async () => p.stream]);
    await flush();
    await vi.advanceTimersByTimeAsync(20_000);
    p.send(line({ t: "heartbeat" }));
    await vi.advanceTimersByTimeAsync(29_999);
    expect(signals[0].aborted).toBe(false);
  });

  it("stop() aborts the connection and never opens another", async () => {
    const p = pipe();
    const { open, signals, stop } = setup([async () => p.stream]);
    await flush();
    stop();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(signals[0].aborted).toBe(true);
    expect(open).toHaveBeenCalledTimes(1);
  });

  it("a handler that throws does not drop the connection", async () => {
    const p = pipe();
    const quiet = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const seen: string[] = [];
    const open = vi.fn(async () => p.stream);
    startOpsStream(
      {
        onEvent: (e) => {
          if (e.t === "transition") throw new TypeError("boom");
          seen.push(e.t);
        },
        onState: () => undefined,
      },
      open,
    );
    await flush();
    p.send(line(snapshotRow(), transitionRow(2), { t: "heartbeat" }));
    await flush();
    await vi.advanceTimersByTimeAsync(5000);
    expect(open).toHaveBeenCalledTimes(1);
    expect(seen).toEqual(["snapshot", "heartbeat"]);
    quiet.mockRestore();
  });
});
