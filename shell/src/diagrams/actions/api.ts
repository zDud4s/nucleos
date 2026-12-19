// §spec diagramas-vivos 7 piece C: the one call the actions need that no page wraps yet. Every other
// action reuses the hook the pages already use (see each component); no endpoint is invented here.
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { apiText } from "../../data/client";
import { keys } from "../../data/keys";

/**
 * Cancel a queued or stuck git request (`POST /vcs/requests/{id}/cancel`, in the daemon's
 * run_queue routes). An empty 200/204 body, so `apiText`, like the run cancel.
 */
export function useCancelVcsRequest() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (id: number) => {
      await apiText(`/vcs/requests/${id}/cancel`, { method: "POST" });
    },
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.waiting.all });
      void queryClient.invalidateQueries({ queryKey: keys.runs.all });
    },
  });
}
