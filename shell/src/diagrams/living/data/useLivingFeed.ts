import { useQueryClient, type QueryClient } from "@tanstack/react-query";
import { useEffect, useSyncExternalStore } from "react";
import { pollerFor, useRingFeed, useVisible } from "../../ring/data/useRingFeed";
import type { LivingFeed } from "../types";
import { livingIo } from "./io";
import { LivingPoller } from "./poller";

/** One poller per app cache, so what was read survives leaving the page. */
const pollers = new WeakMap<QueryClient, LivingPoller>();

function livingFor(client: QueryClient): LivingPoller {
  let poller = pollers.get(client);
  if (!poller) pollers.set(client, (poller = new LivingPoller(livingIo(client), pollerFor(client))));
  return poller;
}

/** The living logo's feed while the caller is mounted and the window shows. */
export function useLivingFeed(): LivingFeed {
  const poller = livingFor(useQueryClient());
  const visible = useVisible();
  // Keeps the ring's poller, whose picture this one is made from, running and nudged.
  useRingFeed();
  useEffect(() => (visible ? poller.start() : undefined), [poller, visible]);
  return useSyncExternalStore(poller.subscribe, poller.getFeed, poller.getFeed);
}
