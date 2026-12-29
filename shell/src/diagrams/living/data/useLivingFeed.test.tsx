// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useLivingFeed } from "./useLivingFeed";

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), openStream: vi.fn() }));
vi.mock("../../../data/client", async (original) => ({
  ...(await original<typeof import("../../../data/client")>()),
  ...daemon,
}));

beforeEach(() => {
  vi.useFakeTimers();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/projects") return [];
    if (path.startsWith("/runs")) return [];
    throw new Error(`unexpected ${path}`);
  });
  daemon.openStream.mockImplementation(() => new Promise(() => {}));
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.clearAllMocks();
});

const wait = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
const reads = (prefix: string) => daemon.apiFetch.mock.calls.filter(([path]) => String(path).startsWith(prefix)).length;

describe("useLivingFeed", () => {
  it("reads while mounted and stops when unmounted", async () => {
    const client = new QueryClient();
    const view = renderHook(() => useLivingFeed(), {
      wrapper: ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>,
    });
    expect(view.result.current.data).toBeUndefined();
    await wait(5000);
    expect(reads("/projects")).toBeGreaterThan(0);
    expect(reads("/runs?")).toBeGreaterThan(1);
    expect(view.result.current.data).toEqual({ projects: [], top: [], idleSessions: 0 });

    view.unmount();
    await wait(1000);
    const after = daemon.apiFetch.mock.calls.length;
    await wait(120_000);
    expect(daemon.apiFetch.mock.calls.length).toBe(after);
  });
});
