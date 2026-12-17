import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { LONG_HIDDEN_MS, getTowerLink, resetTowerLink, useTowerLink } from "./connection";
import { TowerBanner } from "./TowerBanner";

let queryClient: QueryClient;
let reachable: boolean;
let fetchMock: ReturnType<typeof vi.fn>;

function wrap(children: ReactNode) {
  return <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>;
}

function setVisibility(value: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => value });
  document.dispatchEvent(new Event("visibilitychange"));
}

function Probe() {
  const link = useTowerLink();
  return <span data-testid="state">{link.state}</span>;
}

beforeEach(() => {
  resetTowerLink();
  queryClient = new QueryClient();
  reachable = false;
  fetchMock = vi.fn(async () => {
    if (!reachable) throw new TypeError("network down");
    return new Response("{}", { status: 200 });
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  setVisibility("visible");
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("the tower link", () => {
  it("shows the banner after a failed probe on resume and hides it after an ok one", async () => {
    render(wrap(<><Probe /><TowerBanner /></>));
    expect(screen.queryByText("Sem ligação à torre")).toBeNull();

    setVisibility("hidden");
    setVisibility("visible");
    await waitFor(() => expect(screen.getByText("Sem ligação à torre")).toBeTruthy(), { timeout: 5000 });
    expect(screen.getByRole("button", { name: "Tentar de novo" })).toBeTruthy();

    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    reachable = true;
    fireEvent.click(screen.getByRole("button", { name: "Tentar de novo" }));
    await waitFor(() => expect(screen.queryByText("Sem ligação à torre")).toBeNull());
    expect(getTowerLink().state).toBe("ok");
    expect(invalidate).toHaveBeenCalledTimes(1);
  });

  it("treats a 401 as reachable, leaving session loss to the transport", async () => {
    fetchMock.mockResolvedValue(new Response("", { status: 401 }));
    render(wrap(<><Probe /><TowerBanner /></>));
    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    await act(async () => undefined);
    expect(getTowerLink().state).toBe("ok");
  });

  it("probes /auth/session with no-store and an abort signal", async () => {
    render(wrap(<Probe />));
    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    const [path, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    expect(path).toBe("/auth/session");
    expect(init.cache).toBe("no-store");
    expect(init.signal).toBeInstanceOf(AbortSignal);
  });

  it("gives up on a probe that never answers", async () => {
    vi.useFakeTimers();
    fetchMock.mockImplementation(
      (_path: string, init: RequestInit) =>
        new Promise((_resolve, reject) => init.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")))),
    );
    render(wrap(<Probe />));
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(5000);
    expect(getTowerLink().state).toBe("down");
  });

  it("refetches after a long hidden spell even when the link stayed up", async () => {
    reachable = true;
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    const now = vi.spyOn(Date, "now");
    now.mockReturnValue(1_000);
    render(wrap(<Probe />));
    setVisibility("hidden");
    now.mockReturnValue(1_000 + LONG_HIDDEN_MS + 1);
    setVisibility("visible");
    await waitFor(() => expect(invalidate).toHaveBeenCalledTimes(1));
    now.mockRestore();
  });

  it("does not refetch after a short hidden spell", async () => {
    reachable = true;
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    render(wrap(<Probe />));
    setVisibility("hidden");
    setVisibility("visible");
    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    await act(async () => undefined);
    expect(invalidate).not.toHaveBeenCalled();
  });

  it("reacts to a bfcache restore only when persisted", async () => {
    render(wrap(<Probe />));
    const pageshow = (persisted: boolean) => {
      // A plain Event with the flag, so the test does not depend on jsdom's PageTransitionEvent.
      const event = new Event("pageshow");
      Object.defineProperty(event, "persisted", { value: persisted });
      window.dispatchEvent(event);
    };
    pageshow(false);
    expect(fetchMock).not.toHaveBeenCalled();
    pageshow(true);
    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
  });
});
