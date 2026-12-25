import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { getTowerLink, resetTowerLink } from "./connection";
import { TowerBanner } from "./TowerBanner";

let queryClient: QueryClient;
let reachable: boolean;
let fetchMock: ReturnType<typeof vi.fn>;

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
  vi.unstubAllGlobals();
});

function mount() {
  return render(
    <QueryClientProvider client={queryClient}>
      <TowerBanner />
    </QueryClientProvider>,
  );
}

describe("TowerBanner", () => {
  it("renders nothing while the link is ok", () => {
    mount();
    expect(screen.queryByText("Sem ligação à torre")).toBeNull();
  });

  it("appears when a probe fails and goes away after a manual retry that succeeds", async () => {
    mount();
    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(screen.getByText("Sem ligação à torre")).toBeTruthy(), { timeout: 5000 });
    reachable = true;
    fireEvent.click(screen.getByRole("button", { name: "Tentar de novo" }));
    await waitFor(() => expect(screen.queryByText("Sem ligação à torre")).toBeNull());
    expect(getTowerLink().state).toBe("ok");
  });

  it("aborts an in-flight probe on pagehide", async () => {
    let signal: AbortSignal | undefined;
    fetchMock.mockImplementation((_path: string, init: RequestInit) => {
      signal = init.signal ?? undefined;
      return new Promise(() => undefined);
    });
    mount();
    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(signal).toBeDefined());
    expect(signal?.aborted).toBe(false);
    window.dispatchEvent(new Event("pagehide"));
    expect(signal?.aborted).toBe(true);
  });
});
