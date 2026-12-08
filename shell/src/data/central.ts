import { keepPreviousData, useQuery } from "@tanstack/react-query";

import { apiFetch } from "./client";
import { keys } from "./keys";
import { POLL } from "./poll";

/** Who holds a project now, and at which epoch. */
export interface Holder {
  machine_id: string;
  epoch: number;
}

/** One project of the central registry, with the machines that hold it. */
export interface CentralProject {
  project_uid: string;
  slug: string;
  remote: string | null;
  machines: { machine_id: string; name: string }[];
  /** `null` for a registry from before holders existed. */
  holder: Holder | null;
}

/** `GET /central/projects`: the registry (or this node's copy), the sync time and the send state. */
export interface CentralProjects {
  projects: CentralProject[];
  synced_at: string | null;
  pending: number;
  outdated: boolean;
  outdated_reason?: string | null;
}

/**
 * Every project of every node, as this machine knows it. Kept while a refetch fails: a stale list
 * beats an empty one, and the poll is the retry.
 */
export function useCentralProjects() {
  return useQuery({
    queryKey: keys.central.projects,
    queryFn: () => apiFetch<CentralProjects>("/central/projects"),
    refetchInterval: POLL.queue,
    placeholderData: keepPreviousData,
  });
}

/** `GET /central/machines`: this machine first, then every bound node, each by its own name. */
export interface CentralMachines {
  machines: { machine_id: string; name: string }[];
}

export function useCentralMachines() {
  return useQuery({
    queryKey: keys.central.machines,
    queryFn: () => apiFetch<CentralMachines>("/central/machines"),
    placeholderData: keepPreviousData,
  });
}
