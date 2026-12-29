import { useQueryClient, type QueryClient } from "@tanstack/react-query";
import { useEffect, useState, useSyncExternalStore } from "react";
import { useOpsLive } from "../../common/useOps";
import type { RingFeed } from "../types";
import { daemonIo } from "./io";
import { RingPoller } from "./poller";

/** One poller per app cache, so what was read survives leaving the page. */
const pollers = new WeakMap<QueryClient, RingPoller>();

export function pollerFor(client: QueryClient): RingPoller {
  let poller = pollers.get(client);
  if (!poller) pollers.set(client, (poller = new RingPoller(daemonIo(client))));
  return poller;
}

export function useVisible(): boolean {
  const [visible, setVisible] = useState(() => document.visibilityState !== "hidden");
  useEffect(() => {
    const onChange = () => setVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", onChange);
    return () => document.removeEventListener("visibilitychange", onChange);
  }, []);
  return visible;
}

/** The ring's feed while the caller is mounted and the window shows; `null` before the first answer. */
export function useRingFeed(): RingFeed | null {
  const client = useQueryClient();
  const poller = pollerFor(client);
  const visible = useVisible();
  const { store } = useOpsLive();
  useEffect(() => (visible ? poller.start() : undefined), [poller, visible]);
  useEffect(() => store.onTransition((row) => poller.nudge(row)), [poller, store]);
  return useSyncExternalStore(poller.subscribe, poller.getFeed, poller.getFeed);
}
