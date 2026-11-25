import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { apiFetch, isApiRefusal } from "./client";
import { keys } from "./keys";
import { withMachine, type MachineId } from "./machines";

export type { Holder } from "./central";

/** A take refused for a reason the person can act on is a short label, never a sentence. */
export function refusalLabel(error: unknown): { label: string; detail: string } {
  if (isApiRefusal(error)) {
    if (error.code === "stale_epoch") {
      const held = (error.body as { holder?: { machine_id?: string; name?: string } } | null)
        ?.holder;
      const who = held?.name ?? held?.machine_id;
      return {
        label: "Holder changed",
        detail: who === undefined ? error.detail : `Held by ${who}`,
      };
    }
    return { label: "Take refused", detail: error.detail };
  }
  return {
    label: "Take failed",
    detail: error instanceof Error ? error.message : "",
  };
}

/** What a take answers: the new epoch and what the take pulled or cloned. */
export interface TakeResult {
  epoch: number;
  pulled: number;
  conflicts: number;
  cloned: boolean;
}

/**
 * Make `machine` (a shell machine, reached with `apiFetch`'s third argument) the holder of the
 * project. The route is answered by the target itself; `clone.parent_dir` goes only when the
 * person typed a folder, so an untouched default stays the daemon's to resolve.
 */
export function useTakeProject() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ uid, machine, parentDir }: { uid: string; machine: MachineId; parentDir?: string }) => {
      const init = {
        method: "POST",
        body: JSON.stringify(parentDir === undefined ? {} : { clone: { parent_dir: parentDir } }),
      };
      const path = `/central/projects/${encodeURIComponent(uid)}/take`;
      return machine === "here"
        ? apiFetch<TakeResult>(path, init)
        : apiFetch<TakeResult>(path, init, machine);
    },
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.central.projects });
      void queryClient.invalidateQueries({ queryKey: keys.runs.all });
    },
  });
}

/** `GET /central/clone-default`: the folder a first-time clone lands in on that machine, if any. */
export function useCloneDefault(machine: MachineId = "here", enabled = true) {
  return useQuery({
    queryKey: withMachine(keys.central.cloneDefault, machine),
    queryFn: () =>
      machine === "here"
        ? apiFetch<{ parent_dir: string | null }>("/central/clone-default")
        : apiFetch<{ parent_dir: string | null }>("/central/clone-default", undefined, machine),
    enabled,
  });
}
