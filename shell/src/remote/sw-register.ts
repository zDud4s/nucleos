import { useSyncExternalStore } from "react";

/**
 * Service-worker registration and the update flow of the remote build (never imported by the
 * desktop entry). The worker never skips waiting by itself: a new one sits in `waiting` until the
 * user asks, and nothing here reloads the page without that ask.
 */

const HOUR_MS = 60 * 60 * 1000;

// ---- store: `updateReady` ------------------------------------------------------------------

let updateReady = false;
const listeners = new Set<() => void>();

export function setUpdateReady(value: boolean): void {
  if (updateReady === value) return;
  updateReady = value;
  for (const listener of listeners) listener();
}

export function isUpdateReady(): boolean {
  return updateReady;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Whether a newer build is waiting for the user; reusable by any bar that offers "Atualizar". */
export function useUpdateReady(): boolean {
  return useSyncExternalStore(subscribe, isUpdateReady, isUpdateReady);
}

// ---- applying ------------------------------------------------------------------------------

let registration: ServiceWorkerRegistration | null = null;
// Set only by `applyUpdate`: a `controllerchange` caused by anything else must not reload the page.
let applying = false;
let reloaded = false;

let reloader: () => void = () => window.location.reload();

/** Test seam: jsdom cannot stub `location.reload`. */
export function setReloader(fn: () => void): void {
  reloader = fn;
}

function reloadOnce(): void {
  if (reloaded) return;
  reloaded = true;
  reloader();
}

/**
 * The user's tap. Tells the waiting worker to take over; `controllerchange` then reloads once.
 * With no waiting worker (a lazy chunk went missing, or the worker could not update) the page
 * is simply reloaded: the network is the source of the new build.
 */
export function applyUpdate(): void {
  applying = true;
  const waiting = registration?.waiting ?? null;
  if (waiting === null) {
    reloadOnce();
    return;
  }
  waiting.postMessage({ type: "SKIP_WAITING" });
}

// ---- version check -------------------------------------------------------------------------

/** Ask a worker for its build id (`{type:"GET_BUILD"}`); null when it does not answer in time. */
function askBuild(worker: ServiceWorker): Promise<string | null> {
  return new Promise((resolve) => {
    const channel = new MessageChannel();
    const timer = setTimeout(() => resolve(null), 2000);
    channel.port1.onmessage = (event: MessageEvent) => {
      clearTimeout(timer);
      resolve(typeof event.data === "string" ? event.data : null);
    };
    worker.postMessage({ type: "GET_BUILD" }, [channel.port2]);
  });
}

/**
 * Compare `/version.json` (never cached) with the build of the worker in control. A difference
 * with no waiting worker means the worker could not update by itself: offer the update anyway.
 */
export async function checkBuild(): Promise<void> {
  const controller = navigator.serviceWorker?.controller;
  if (controller === null || controller === undefined) return;
  try {
    const response = await fetch("/version.json", { cache: "no-store" });
    if (!response.ok) return;
    const body = (await response.json()) as { build?: unknown };
    if (typeof body.build !== "string") return;
    const current = await askBuild(controller);
    if (current !== null && current !== body.build) setUpdateReady(true);
  } catch {
    // Offline or a malformed file: the check is best effort.
  }
}

// ---- registration --------------------------------------------------------------------------

function watch(reg: ServiceWorkerRegistration): void {
  if (reg.waiting !== null) setUpdateReady(true);
  reg.addEventListener("updatefound", () => {
    const worker = reg.installing;
    if (worker === null) return;
    worker.addEventListener("statechange", () => {
      // `installed` with a controller means an older worker still runs the page: this one waits.
      if (worker.state === "installed" && navigator.serviceWorker.controller !== null) setUpdateReady(true);
    });
  });
}

function refresh(reg: ServiceWorkerRegistration): void {
  void reg.update().catch(() => {});
  void checkBuild();
}

/** Register `/sw.js` after `load` and start the update machinery. Returns false when unsupported. */
export function registerServiceWorker(): boolean {
  if (typeof navigator === "undefined" || !("serviceWorker" in navigator)) return false;
  const container = navigator.serviceWorker;

  container.addEventListener("controllerchange", () => {
    if (applying) reloadOnce();
  });
  // A lazy chunk of the old build that the new deploy removed: offer the same "Atualizar".
  window.addEventListener("vite:preloadError", (event) => {
    event.preventDefault();
    setUpdateReady(true);
  });

  const start = () => {
    container
      .register("/sw.js", { scope: "/" })
      .then((reg) => {
        registration = reg;
        watch(reg);
        document.addEventListener("visibilitychange", () => {
          if (document.visibilityState === "visible") refresh(reg);
        });
        setInterval(() => refresh(reg), HOUR_MS);
        void checkBuild();
      })
      .catch(() => {
        // No worker (private mode, blocked): the app works without it.
      });
  };
  if (document.readyState === "complete") start();
  else window.addEventListener("load", start, { once: true });
  return true;
}

/** Test seam: forget module state. */
export function resetForTests(): void {
  updateReady = false;
  registration = null;
  applying = false;
  reloaded = false;
  listeners.clear();
}
