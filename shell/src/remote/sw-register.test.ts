import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  applyUpdate,
  isUpdateReady,
  registerServiceWorker,
  resetForTests,
  setReloader,
  setUpdateReady,
} from "./sw-register";

type Listener = (event?: unknown) => void;

function setup(opts: { waiting?: boolean; controller?: boolean } = {}) {
  const containerListeners: Record<string, Listener> = {};
  const regListeners: Record<string, Listener> = {};
  const waiting = opts.waiting ? { postMessage: vi.fn() } : null;
  const reg = {
    waiting,
    installing: null as unknown,
    update: vi.fn(async () => {}),
    addEventListener: (type: string, fn: Listener) => {
      regListeners[type] = fn;
    },
  };
  const register = vi.fn(async () => reg);
  vi.stubGlobal("navigator", {
    serviceWorker: {
      register,
      controller: opts.controller === false ? null : { postMessage: vi.fn() },
      addEventListener: (type: string, fn: Listener) => {
        containerListeners[type] = fn;
      },
    },
  });
  return { reg, register, waiting, containerListeners, regListeners };
}

const reload = vi.fn();

beforeEach(() => {
  resetForTests();
  reload.mockClear();
  setReloader(reload);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("registerServiceWorker", () => {
  it("registers /sw.js with scope / once the page has loaded", async () => {
    const { register } = setup();
    Object.defineProperty(document, "readyState", { value: "complete", configurable: true });
    expect(registerServiceWorker()).toBe(true);
    await Promise.resolve();
    expect(register).toHaveBeenCalledWith("/sw.js", { scope: "/" });
  });

  it("reports unsupported without a service worker container", () => {
    vi.stubGlobal("navigator", {});
    expect(registerServiceWorker()).toBe(false);
  });

  it("marks the update ready when a worker is already waiting", async () => {
    setup({ waiting: true });
    Object.defineProperty(document, "readyState", { value: "complete", configurable: true });
    registerServiceWorker();
    await vi.waitFor(() => expect(isUpdateReady()).toBe(true));
  });

  it("vite:preloadError offers the update and prevents the default", () => {
    setup();
    registerServiceWorker();
    const event = new Event("vite:preloadError", { cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    expect(isUpdateReady()).toBe(true);
  });
});

describe("applyUpdate", () => {
  it("posts SKIP_WAITING and reloads once on controllerchange, never before the tap", async () => {
    const { waiting, containerListeners } = setup({ waiting: true });
    Object.defineProperty(document, "readyState", { value: "complete", configurable: true });
    registerServiceWorker();
    await vi.waitFor(() => expect(isUpdateReady()).toBe(true));

    containerListeners.controllerchange?.();
    expect(reload).not.toHaveBeenCalled();

    applyUpdate();
    expect(waiting?.postMessage).toHaveBeenCalledWith({ type: "SKIP_WAITING" });
    expect(reload).not.toHaveBeenCalled();

    containerListeners.controllerchange?.();
    containerListeners.controllerchange?.();
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("reloads directly when no worker is waiting", () => {
    setUpdateReady(true);
    applyUpdate();
    expect(reload).toHaveBeenCalledTimes(1);
  });
});
