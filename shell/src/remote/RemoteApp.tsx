import React from "react";
import type { Root } from "react-dom/client";
import { QueryClientProvider, type QueryClient } from "@tanstack/react-query";
import { onSessionLost } from "../data/transport";
import { Button, LogoMark } from "../ui";
import { Pairing } from "./Pairing";
import { TowerBanner } from "./TowerBanner";
import { fetchSession } from "./session";

export type MountMain = (root: Root, queryClient: QueryClient) => void;

/** The first wait before asking again when the tower does not answer; it doubles up to the cap. */
export const RETRY_FIRST_MS = 1000;
export const RETRY_CAP_MS = 30_000;

/**
 * Decide between the pairing screen and the app, and keep deciding.
 *
 * Authenticated -> the main window's tree (never the quick-capture or notch windows: those are
 * Tauri windows and have no meaning in a tab). Otherwise the pairing gate. A lost session (the
 * transport saw a 401) empties the query cache, so nothing of the old session lingers, and returns
 * to the gate. `mountMain` is a parameter so the gate can be tested without the whole router.
 *
 * A network error or a 5xx says nothing about the session, so it never leads to the pairing screen:
 * the gate shows that it is reconnecting and asks again with backoff (and at once when the page
 * comes back or the device gets a network). Returns the unsubscribe.
 */
export function startRemoteApp(root: Root, queryClient: QueryClient, mountMain: MountMain): () => void {
  const showPairing = () => {
    root.render(
      <React.StrictMode>
        <QueryClientProvider client={queryClient}>
          <TowerBanner />
          <Pairing onPaired={() => mountMain(root, queryClient)} />
        </QueryClientProvider>
      </React.StrictMode>,
    );
  };

  let timer: ReturnType<typeof setTimeout> | undefined;
  let delay = RETRY_FIRST_MS;
  let asking = false;
  let settled = false;

  const settle = () => {
    settled = true;
    clearTimeout(timer);
    window.removeEventListener("online", retryNow);
    document.removeEventListener("visibilitychange", onVisibility);
  };

  const ask = async () => {
    if (asking || settled) return;
    asking = true;
    clearTimeout(timer);
    const result = await fetchSession();
    asking = false;
    if (settled) return;
    if (result.kind === "network") {
      showReconnecting();
      timer = setTimeout(() => void ask(), delay);
      delay = Math.min(delay * 2, RETRY_CAP_MS);
      return;
    }
    settle();
    if (result.kind === "ok") mountMain(root, queryClient);
    else showPairing();
  };

  const retryNow = () => void ask();
  const onVisibility = () => {
    if (document.visibilityState === "visible") retryNow();
  };

  const showReconnecting = () => {
    root.render(
      <React.StrictMode>
        <div className="app-takeover app-takeover-quiet" role="status">
          <div className="app-takeover-card">
            <LogoMark mode="boot" size={112} label="reconnecting" />
            <p className="app-takeover-hint">A ligar à torre…</p>
            <Button onClick={retryNow}>Tentar de novo</Button>
          </div>
        </div>
      </React.StrictMode>,
    );
  };

  const unsubscribe = onSessionLost(() => {
    settle();
    queryClient.clear();
    showPairing();
  });

  window.addEventListener("online", retryNow);
  document.addEventListener("visibilitychange", onVisibility);
  void ask();

  return () => {
    settle();
    unsubscribe();
  };
}
