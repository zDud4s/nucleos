/** The incident ticket of a red master, from `GET /projects/{id}/tasks` (live tasks only). */
import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "../../data/client";

/** The key every red-master incident is filed under. */
export const INCIDENT_KEY = "master-red";

export interface IncidentTask {
  id: number;
  key: string;
  kind: string;
  title: string;
  status: string;
  holder_kind: string | null;
  holder_id: string | null;
  holder_worktree: string | null;
  offered_to: { kind: string; id: string; worktree: string | null } | null;
}

export function useIncidentTasks(projectId: string) {
  return useQuery({
    queryKey: ["projects", projectId, "tasks"] as const,
    queryFn: () => apiFetch<{ tasks?: IncidentTask[] }>(`/projects/${encodeURIComponent(projectId)}/tasks`),
    refetchInterval: 30_000,
  });
}

/** Who has the ticket, in one line. */
export function holderLine(task: IncidentTask): string {
  if (task.holder_kind !== null) return `held by ${task.holder_kind} ${task.holder_id ?? ""}`.trim();
  if (task.offered_to !== null) return `offered to ${task.offered_to.kind} ${task.offered_to.id}`;
  return "nobody holds it";
}
