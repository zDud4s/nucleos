import { useCallback, useEffect, useSyncExternalStore } from "react";
import { useQueryClient, type QueryClient } from "@tanstack/react-query";

/**
 * Whether the tower answers, as the phone sees it.
 *
 * The source of truth is a health probe, never `navigator.onLine`: Wi-Fi without a route to the
 * tailnet reports online while every call fails. The probe reuses `/auth/session` (the call the
 * pairing gate already makes, a read that needs no new route). A 401 means the tower answered, so
 * it counts as reachable and the session-lost path (`onSessionLost` -> pairing) stays the only one
 * that reacts to it.
 *
 * Triggers: the page becoming visible, `pageshow` from the bfcache, `online`, a manual retry, and a
 * slow recheck while down. There is no `unload`/`beforeunload` anywhere: they block the bfcache.
 */
export type TowerLinkState = "ok" | "checking" | "down";

export interface TowerLinkSnapshot {
  state: TowerLinkState;
  /** Why it is down, for the tip on the banner label; null while not down. */
  cause: "offline" | "unreachable" | null;
  /** A probe is in flight (a down link stays `down` meanwhile, so the banner does not flicker). */
  busy: boolean;
}

/** The probe gives up after this long. Inside the 3-5 s the spec allows. */
export const PROBE_TIMEOUT_MS = 4000;
/** A page hidden for longer than this is probed and refetched on return. */
export const LONG_HIDDEN_MS = 30_000;
/** How often a down link is probed again while the page is visible. */
export const DOWN_RECHECK_MS = 15_000;

const SESSION_PATH = "/auth/session";

let snapshot: TowerLinkSnapshot = { state: "ok", cause: null, busy: false };
const listeners = new Set<() => void>();

function publish(next: TowerLinkSnapshot): void {
  if (next.state === snapshot.state && next.cause === snapshot.cause && next.busy === snapshot.busy) return;
  snapshot = next;
  for (const listener of [...listeners]) listener();
}

export function getTowerLink(): TowerLinkSnapshot {
  return snapshot;
}

export function subscribeTowerLink(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** Test seam: back to the initial state. */
export function resetTowerLink(): void {
  snapshot = { state: "ok", cause: null, busy: false };
}

let inFlight: AbortController | null = null;
let generation = 0;

/** One probe. True when the tower answered (any answer below 500, so a 401 counts). */
async function probe(): Promise<boolean> {
  inFlight?.abort();
  const controller = new AbortController();
  inFlight = controller;
  const timer = setTimeout(() => controller.abort(), PROBE_TIMEOUT_MS);
  try {
    const response = await fetch(SESSION_PATH, {
      cache: "no-store",
      credentials: "same-origin",
      headers: { "X-Nucleos-Csrf": "1" },
      signal: controller.signal,
    });
    return response.ok || response.status === 401;
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
    if (inFlight === controller) inFlight = null;
  }
}

/**
 * Probe and fold the answer into the store. `refetch` forces `invalidateQueries()` even when the
 * link was never down (a long hidden spell or a bfcache restore); a `down -> ok` always refetches.
 */
export async function checkTowerLink(queryClient: QueryClient, refetch = false): Promise<boolean> {
  const mine = ++generation;
  const wasDown = snapshot.state === "down";
  publish({ state: wasDown ? "down" : "checking", cause: snapshot.cause, busy: true });
  const reachable = await probe();
  if (mine !== generation) return reachable; // a newer probe owns the state
  if (reachable) {
    publish({ state: "ok", cause: null, busy: false });
    if (wasDown || refetch) void queryClient.invalidateQueries();
  } else {
    publish({ state: "down", cause: typeof navigator !== "undefined" && navigator.onLine === false ? "offline" : "unreachable", busy: false });
  }
  return reachable;
}

let installed = 0;
let uninstall: (() => void) | null = null;

/** Hooks the page-lifecycle triggers once, however many components ask. Returns the release. */
function install(queryClient: QueryClient): () => void {
  installed += 1;
  if (installed === 1) uninstall = attach(queryClient);
  return () => {
    installed -= 1;
    if (installed === 0) {
      uninstall?.();
      uninstall = null;
    }
  };
}

function attach(queryClient: QueryClient): () => void {
  let hiddenAt: number | null = document.visibilityState === "hidden" ? Date.now() : null;
  let recheck: ReturnType<typeof setInterval> | undefined;

  const stopRecheck = () => {
    clearInterval(recheck);
    recheck = undefined;
  };
  const startRecheck = () => {
    if (recheck !== undefined) return;
    recheck = setInterval(() => {
      if (snapshot.state === "down" && document.visibilityState === "visible") void checkTowerLink(queryClient);
    }, DOWN_RECHECK_MS);
  };
  const onStore = () => (snapshot.state === "down" ? startRecheck() : stopRecheck());
  listeners.add(onStore);

  const onVisibility = () => {
    if (document.visibilityState === "hidden") {
      hiddenAt = Date.now();
      return;
    }
    const long = hiddenAt !== null && Date.now() - hiddenAt > LONG_HIDDEN_MS;
    hiddenAt = null;
    void checkTowerLink(queryClient, long);
  };
  const onPageShow = (event: PageTransitionEvent) => {
    if (!event.persisted) return;
    hiddenAt = null;
    void checkTowerLink(queryClient, true);
  };
  // Not `unload`: that blocks the bfcache. `pagehide` only stops what is in flight.
  const onPageHide = () => {
    inFlight?.abort();
    stopRecheck();
  };
  const onOnline = () => void checkTowerLink(queryClient);

  document.addEventListener("visibilitychange", onVisibility);
  window.addEventListener("pageshow", onPageShow);
  window.addEventListener("pagehide", onPageHide);
  window.addEventListener("online", onOnline);
  return () => {
    document.removeEventListener("visibilitychange", onVisibility);
    window.removeEventListener("pageshow", onPageShow);
    window.removeEventListener("pagehide", onPageHide);
    window.removeEventListener("online", onOnline);
    listeners.delete(onStore);
    stopRecheck();
    inFlight?.abort();
  };
}

export interface TowerLink extends TowerLinkSnapshot {
  /** The manual retry: probe now. */
  retry: () => void;
}

/** The link to the tower. Mount it where the banner or the stale marker is read (remote only). */
export function useTowerLink(): TowerLink {
  const queryClient = useQueryClient();
  const current = useSyncExternalStore(subscribeTowerLink, getTowerLink, getTowerLink);
  useEffect(() => install(queryClient), [queryClient]);
  const retry = useCallback(() => void checkTowerLink(queryClient), [queryClient]);
  return { ...current, retry };
}
