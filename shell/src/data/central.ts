import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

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

/** `GET /central/state`: what this machine is among the linked ones. */
export interface CentralState {
  role: "central" | "node" | "unset";
  protocol_version: number;
  machine_id: string;
  /** On a linked machine: its central, and whether that central stopped accepting it. */
  link: { origin: string; refused: boolean } | null;
}

export function useCentralState() {
  return useQuery({
    queryKey: keys.central.state,
    queryFn: () => apiFetch<CentralState>("/central/state"),
    refetchInterval: POLL.queue,
  });
}

/** One change of this machine's role. What it holds, lists and syncs all follow from the role. */
function useRoleChange<T>(change: (input: T) => Promise<unknown>) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: change,
    retry: false,
    onSettled: () =>
      Promise.all([
        queryClient.invalidateQueries({ queryKey: ["central"] }),
        queryClient.invalidateQueries({ queryKey: ["remote", "devices"] }),
      ]),
  });
}

/** `PUT /central/role`: this machine becomes the central. */
export function useBecomeCentral() {
  return useRoleChange<void>(() =>
    apiFetch("/central/role", { method: "PUT", body: JSON.stringify({ role: "central" }) }),
  );
}

/** `POST /central/handoff/demote`: stops being the central and revokes every linked machine, in one step. */
export function useStopCentral() {
  return useRoleChange<void>(() => apiFetch("/central/handoff/demote", { method: "POST" }));
}

/** `POST /central/join`: links this machine to a central with a pairing code made there. */
export function useJoinCentral() {
  return useRoleChange<{ origin: string; code: string }>((body) =>
    apiFetch("/central/join", { method: "POST", body: JSON.stringify(body) }),
  );
}

/** `DELETE /central/join`: forgets the central. What was copied here stays. */
export function useLeaveCentral() {
  return useRoleChange<void>(() => apiFetch("/central/join", { method: "DELETE" }));
}
