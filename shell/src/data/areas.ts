import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";
import { POLL } from "./poll";

/** One element of `GET /areas`. */
export interface AreaSummary {
  slug: string;
  display_name: string;
  permanent: number;
  trial: number;
  agents: number;
  study_in_flight: boolean;
  last_study_at: string | null;
}

export interface AreaExam {
  rounds: number;
  gain: number | null;
}

/** One element of `AreaView.rows`. */
export interface AreaRowView {
  id: number;
  title: string;
  body: string;
  trial: boolean;
  /** `'study' | 'distiller' | 'seed'`. */
  source: string;
  evidence: string | null;
  trial_started_at: string | null;
  shown_count: number;
  outcome_count: number;
  green_count: number;
  /** `null` for permanent rows. */
  exam: AreaExam | null;
}

/** `GET /areas/{slug}`. */
export interface AreaView {
  slug: string;
  display_name: string;
  study_in_flight: boolean;
  last_study_at: string | null;
  rows: AreaRowView[];
}

/** The note a permanent row carries when its owner takes it back. */
export const REMOVED_BY_OWNER = "removed by the owner";

export function useAreas() {
  return useQuery({
    queryKey: keys.areas.list,
    queryFn: () => apiFetch<AreaSummary[]>("/areas"),
    refetchInterval: POLL.queue,
  });
}

export function useArea(slug: string | null) {
  return useQuery({
    queryKey: keys.areas.one(slug ?? ""),
    queryFn: () => apiFetch<AreaView>(`/areas/${encodeURIComponent(slug ?? "")}`),
    enabled: slug !== null,
  });
}

/** Mutations here are settled decisions: never retried, caches refetched either way. */
function useAreaMutation<Input>(
  mutationFn: (input: Input) => Promise<void>,
  extraKeys: readonly (readonly unknown[])[] = [],
) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn,
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.areas.all });
      void queryClient.invalidateQueries({ queryKey: keys.knowledge.all });
      for (const queryKey of extraKeys) void queryClient.invalidateQueries({ queryKey });
    },
  });
}

/** The owner makes an area by name; the daemon answers with the slug it settled on. */
export function useCreateArea() {
  return useAreaMutation<string>(async (name) => {
    await apiFetch<unknown>("/areas", { method: "POST", body: JSON.stringify({ name }) });
  });
}

/** A trial row is retired; a permanent one is reverted with the owner's note. */
export function useRemoveAreaRow() {
  return useAreaMutation<AreaRowView>(async (row) => {
    const id = encodeURIComponent(String(row.id));
    if (row.trial) {
      await apiFetch<void>(`/knowledge/${id}/retire-trial`, { method: "POST" });
    } else {
      await apiFetch<void>(`/knowledge/${id}/revert`, {
        method: "POST",
        body: JSON.stringify({ note: REMOVED_BY_OWNER }),
      });
    }
  });
}

export function useKeepAreaRow() {
  return useAreaMutation<number>(async (id) => {
    await apiFetch<void>(`/knowledge/${encodeURIComponent(String(id))}/confirm-trial`, {
      method: "POST",
    });
  });
}

// `AGENT_KEYS` is module-private in `data/agents`; this is the same list key.
const AGENTS_LIST_KEY = [...keys.agents.all, "list"] as const;

export function useSetAgentArea() {
  return useAreaMutation<{ agentId: string; area: string | null }>(
    async ({ agentId, area }) => {
      await apiFetch<void>(`/agents/${encodeURIComponent(agentId)}/area`, {
        method: "PUT",
        body: JSON.stringify({ area }),
      });
    },
    [AGENTS_LIST_KEY],
  );
}

/** PURE: the exam gain as a signed two-decimal figure. */
export function gainLabel(exam: AreaExam | null): string {
  if (exam === null) return "-";
  if (exam.gain === null) return "No gain yet";
  const text = exam.gain.toFixed(2);
  return exam.gain >= 0 ? `+${text}` : text;
}
