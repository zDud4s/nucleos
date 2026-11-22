import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { apiFetch } from "./client";
import { keys } from "./keys";
import { withMachine, type MachineId } from "./machines";

export type { Holder } from "./central";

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
