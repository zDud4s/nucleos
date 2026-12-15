import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createOpsStore } from "./opsStore";
import { useOpsLive, useOpsSnapshot } from "./useOps";

// `useOps.ts` imports the real client, which imports the Tauri bridge; every test injects its own.
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

afterEach(cleanup);

const enc = new TextEncoder();
const line = (...rows: unknown[]) => rows.map((r) => `${JSON.stringify(r)}\n`).join("");

function pipe() {
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const stream = new ReadableStream<Uint8Array>({ start: (c) => void (controller = c) });
  return { stream, send: (text: string) => controller.enqueue(enc.encode(text)) };
}

describe("useOpsLive", () => {
  it("opens /ops/live, follows snapshot then transition, and exposes the store", async () => {
    const p = pipe();
    const paths: string[] = [];
    const open = vi.fn(async (path: string) => {
      paths.push(path);
      return p.stream;
    });
    const store = createOpsStore(() => Date.parse("2026-12-14T10:00:00Z"));
    const fired: number[] = [];
    store.onTransition((r) => fired.push(r.seq));
    const { result, unmount } = renderHook(() => useOpsLive(open, store));
    await waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    expect(paths).toEqual(["/ops/live"]);
    expect(result.current.store).toBe(store);

    act(() => p.send(line({ t: "snapshot", seq: 3, stages: [{ stage: "queued", count: 1, items: [] }] })));
    await waitFor(() => expect(result.current.connection).toBe("live"));
    expect(result.current.snapshot?.stages[0].stage).toBe("queued");
    expect(fired).toEqual([]); // the snapshot is not news

    act(() =>
      p.send(line({ t: "transition", seq: 4, entity_kind: "task", id: "a", from: "queued", to: "running", at: "2026-12-14T10:00:00Z" })),
    );
    await waitFor(() => expect(result.current.seq).toBe(4));
    expect(fired).toEqual([4]);
    unmount();
  });

  it("aborts the connection on unmount", async () => {
    const p = pipe();
    let signal!: AbortSignal;
    const open = vi.fn(async (_path: string, s: AbortSignal) => {
      signal = s;
      return p.stream;
    });
    const { unmount } = renderHook(() => useOpsLive(open));
    await waitFor(() => expect(open).toHaveBeenCalled());
    unmount();
    expect(signal.aborted).toBe(true);
  });
});

describe("useOpsSnapshot", () => {
  it("fetches /ops/snapshot once and parses it", async () => {
    const fetcher = vi.fn(async () => ({ seq: 2, stages: [{ stage: "s", count: 4, oldest_age_s: 10, items: [] }], skeleton_stale: true }));
    const { result } = renderHook(() => useOpsSnapshot(fetcher));
    expect(result.current.loading).toBe(true);
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(fetcher).toHaveBeenCalledTimes(1);
    expect(fetcher).toHaveBeenCalledWith("/ops/snapshot");
    expect(result.current.snapshot?.stages[0]).toMatchObject({ stage: "s", count: 4, oldest_age_s: 10 });
    expect(result.current.snapshot?.skeleton_stale).toBe(true);
    expect(result.current.error).toBeNull();
  });

  it("reports a failed fetch and an unreadable body", async () => {
    const boom = new Error("down");
    const failing = vi.fn(async () => Promise.reject(boom));
    const a = renderHook(() => useOpsSnapshot(failing));
    await waitFor(() => expect(a.result.current.loading).toBe(false));
    expect(a.result.current.error).toBe(boom);
    expect(a.result.current.snapshot).toBeNull();

    const junk = vi.fn(async () => ({ nope: true }));
    const b = renderHook(() => useOpsSnapshot(junk));
    await waitFor(() => expect(b.result.current.loading).toBe(false));
    expect(b.result.current.error).toBeInstanceOf(Error);
  });

  it("reload fetches again", async () => {
    const fetcher = vi.fn(async () => ({ stages: [] }));
    const { result } = renderHook(() => useOpsSnapshot(fetcher));
    await waitFor(() => expect(result.current.loading).toBe(false));
    act(() => result.current.reload());
    await waitFor(() => expect(fetcher).toHaveBeenCalledTimes(2));
  });
});
