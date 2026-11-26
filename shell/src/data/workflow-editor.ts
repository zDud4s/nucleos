// §spec editor-visual-de-workflows
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch, isApiRefusal, type ApiRefusal } from "./client";
import { keys } from "./keys";

/** One node as `graph.yaml` holds it. Absent optionals are omitted, never null. */
export interface RawNode {
  id: string;
  type: "agent" | "command" | "decision" | "fan";
  label?: string;
  body?: string;
  agent?: string;
  tool?: string;
  model?: string;
  effort?: string;
  contract?: string;
  command?: string;
  cwd?: string;
  timeout?: string;
  condition?: string;
  source?: string;
  each?: string[];
  concurrency?: number;
  join?: string;
}

/** `when` and `verdict` are never both set. */
export interface RawEdge {
  from: string;
  to: string;
  when?: string;
  verdict?: "pass" | "fail";
}

export interface RawGraph {
  nodes: RawNode[];
  edges: RawEdge[];
  [key: string]: unknown;
}

/** `edge` indexes the edges that were sent. */
export interface Problem {
  node?: string;
  edge?: number;
  message: string;
}

export interface WorkflowSource {
  revision: string;
  graph: RawGraph;
  bodies: Record<string, string>;
  problems: Problem[];
}

export interface SaveInput {
  projectId: string;
  name: string;
  graph: RawGraph;
  bodies: Record<string, string>;
  revision: string;
  renames?: Record<string, string>;
}

function base(projectId: string, name: string): string {
  return `/projects/${encodeURIComponent(projectId)}/workflows/${encodeURIComponent(name)}`;
}

/** Read once per edit session: the editor owns the draft, so nothing refetches under it. */
export function useWorkflowSource(projectId: string, name: string | null) {
  return useQuery({
    queryKey: keys.projects.workflowSource(projectId, name ?? ""),
    queryFn: () => apiFetch<WorkflowSource>(`${base(projectId, name ?? "")}/graph/source`),
    enabled: name !== null,
    retry: false,
    staleTime: Infinity,
    gcTime: 0,
  });
}

export function useValidateGraph() {
  return useMutation({
    mutationFn: ({ projectId, name, graph }: { projectId: string; name: string; graph: RawGraph }) =>
      apiFetch<{ ok: boolean; errors: Problem[] }>(`${base(projectId, name)}/graph/validate`, {
        method: "POST",
        body: JSON.stringify({ graph }),
      }),
    retry: false,
  });
}

export function useSaveGraph() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ projectId, name, graph, bodies, revision, renames }: SaveInput) =>
      apiFetch<{ revision: string }>(`${base(projectId, name)}/graph`, {
        method: "PUT",
        body: JSON.stringify({
          graph,
          bodies,
          revision,
          ...(renames !== undefined && Object.keys(renames).length > 0 ? { renames } : {}),
        }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.all });
    },
  });
}

function useCreating(path: (projectId: string, name: string) => string, withName: boolean) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ projectId, name }: { projectId: string; name: string }) =>
      apiFetch<void>(path(projectId, name), {
        method: "POST",
        ...(withName ? { body: JSON.stringify({ name }) } : {}),
      }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.all });
      void queryClient.invalidateQueries({ queryKey: keys.workflows.all });
    },
  });
}

export function useNewWorkflow() {
  return useCreating((projectId) => `/projects/${encodeURIComponent(projectId)}/workflows/new`, true);
}

export function useCopyToEdit() {
  return useCreating((projectId, name) => `${base(projectId, name)}/copy-to-edit`, false);
}

/** The `errors` list a 422 `invalid_graph` carries; empty for any other error. */
export function problemsFromRefusal(error: unknown): Problem[] {
  if (!isApiRefusal(error) || error.status !== 422) return [];
  const body = error.body as { errors?: unknown } | null | undefined;
  return Array.isArray(body?.errors) ? (body.errors as Problem[]) : [];
}

export function isRevisionConflict(error: unknown): error is ApiRefusal {
  return isApiRefusal(error) && error.status === 409 && error.code === "revision_conflict";
}
