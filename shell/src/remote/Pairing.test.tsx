(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
import { afterEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { QueryClient } from "@tanstack/react-query";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { emitSessionLost } from "../data/transport";
import { startRemoteApp } from "./RemoteApp";

const SESSION = { device_id: "d1", name: "Laptop", access_level: "full", expires_at: "2027-01-01T00:00:00Z" };

function json(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), { status, headers });
}

function setup(routes: Record<string, () => Response>) {
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string) => {
      const route = routes[url];
      if (route === undefined) throw new Error(`unexpected fetch ${url}`);
      return route();
    }),
  );
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const queryClient = new QueryClient();
  const mountMain = vi.fn((r: ReturnType<typeof createRoot>) => {
    act(() => r.render(<p>the app</p>));
  });
  let stop = () => {};
  act(() => {
    stop = startRemoteApp(root, queryClient, mountMain);
  });
  return { root, queryClient, mountMain, stop: () => stop() };
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

describe("the pairing gate", () => {
  it("a good code shows the app, a bad code shows the refusal", async () => {
    let accept = false;
    const { mountMain, stop } = setup({
      "/auth/session": () => json(401, { error: "session_invalid" }),
      "/auth/pair": () => (accept ? json(200, SESSION) : json(401, { error: "invalid_code" })),
    });

    const input = await screen.findByLabelText("Pairing code");
    fireEvent.change(input, { target: { value: "abcde fghij" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Pair" }));
    });
    expect((await screen.findByRole("alert")).textContent).toMatch(/not accepted/);
    expect(mountMain).not.toHaveBeenCalled();

    accept = true;
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Pair" }));
    });
    expect(await screen.findByText("the app")).toBeTruthy();
    expect(mountMain).toHaveBeenCalledTimes(1);

    const calls = vi.mocked(fetch).mock.calls;
    const body = JSON.parse((calls[calls.length - 1]?.[1] as RequestInit).body as string);
    expect(body.code).toBe("ABCDEFGHIJ");
    stop();
  });

  it("marks the code as a one-time code and sends a double submit once", async () => {
    let release: () => void = () => {};
    const gate = new Promise<void>((resolve) => (release = resolve));
    let pairCalls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        if (url === "/auth/session") return json(401, { error: "session_invalid" });
        if (url === "/auth/pair") {
          pairCalls += 1;
          await gate;
          return json(401, { error: "invalid_code" });
        }
        throw new Error(`unexpected fetch ${url}`);
      }),
    );
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    let stop = () => {};
    act(() => {
      stop = startRemoteApp(root, new QueryClient(), vi.fn());
    });

    const input = (await screen.findByLabelText("Pairing code")) as HTMLInputElement;
    expect(input.getAttribute("autocomplete")).toBe("one-time-code");
    fireEvent.change(input, { target: { value: "abcde fghij" } });
    const form = screen.getByRole("form", { name: "Pair this browser" });
    await act(async () => {
      fireEvent.submit(form);
      fireEvent.submit(form);
    });
    expect(pairCalls).toBe(1);
    expect((screen.getByRole("button", { name: "Pairing…" }) as HTMLButtonElement).disabled).toBe(true);
    await act(async () => release());
    stop();
  });

  it("a session-lost signal returns to the pairing screen", async () => {
    const { queryClient, stop } = setup({ "/auth/session": () => json(200, SESSION) });
    expect(await screen.findByText("the app")).toBeTruthy();
    queryClient.setQueryData(["x"], 1);

    act(() => emitSessionLost());

    await waitFor(() => expect(screen.getByLabelText("Pairing code")).toBeTruthy());
    expect(queryClient.getQueryData(["x"])).toBeUndefined();
    stop();
  });
});

describe("an unreachable tower", () => {
  it.each([
    ["a network error", () => Promise.reject(new TypeError("offline"))],
    ["a 503", () => Promise.resolve(json(503, {}))],
  ])("keeps the session on %s, says it is reconnecting and retries by itself", async (_name, failure) => {
    vi.useFakeTimers();
    let up = false;
    vi.stubGlobal(
      "fetch",
      vi.fn(() => (up ? Promise.resolve(json(200, SESSION)) : failure())),
    );
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    const mountMain = vi.fn();
    let stop = () => {};
    await act(async () => {
      stop = startRemoteApp(root, new QueryClient(), mountMain);
    });
    expect(screen.getByRole("button", { name: "Tentar de novo" })).toBeTruthy();
    expect(screen.queryByLabelText("Pairing code")).toBeNull();

    await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
    expect(vi.mocked(fetch)).toHaveBeenCalledTimes(2);
    // The wait doubles.
    await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
    expect(vi.mocked(fetch)).toHaveBeenCalledTimes(2);

    up = true;
    await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
    expect(mountMain).toHaveBeenCalledTimes(1);
    expect(screen.queryByLabelText("Pairing code")).toBeNull();
    stop();
    vi.useRealTimers();
  });
});

describe("installing", () => {
  const unpaired = { "/auth/session": () => json(401, { error: "session_invalid" }) };

  it("shows Instalar only after beforeinstallprompt, and taps run the prompt", async () => {
    const { stop } = setup(unpaired);
    await screen.findByLabelText("Pairing code");
    expect(screen.queryByRole("button", { name: "Instalar" })).toBeNull();

    const prompt = vi.fn(async () => undefined);
    const event = Object.assign(new Event("beforeinstallprompt", { cancelable: true }), { prompt });
    // The field can be on screen before the effect that listens has run, so offer the event until it is heard.
    await waitFor(() => {
      window.dispatchEvent(event);
      expect(screen.getByRole("button", { name: "Instalar" })).toBeTruthy();
    });
    expect(event.defaultPrevented).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "Instalar" }));
    expect(prompt).toHaveBeenCalledTimes(1);

    act(() => void window.dispatchEvent(new Event("appinstalled")));
    expect(screen.queryByRole("button", { name: "Instalar" })).toBeNull();
    stop();
  });

  it("explains Add to Home Screen on iOS that is not installed, and only there", async () => {
    // Spreading navigator would drop its prototype getters (platform), so spy on the one getter instead.
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)");
    const { stop } = setup(unpaired);
    await screen.findByLabelText("Pairing code");
    expect(screen.getByText("Instalar")).toBeTruthy();
    stop();
  });

  it("shows nothing about installing on an ordinary desktop browser", async () => {
    const { stop } = setup(unpaired);
    await screen.findByLabelText("Pairing code");
    expect(screen.queryByText("Instalar")).toBeNull();
    stop();
  });
});
