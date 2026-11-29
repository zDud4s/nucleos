import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import type { AnalyticsDays } from "./analytics";

/**
 * Devtime tasks and time metrics (spec 2026-10-04-devtime-design §4, §6). Shapes mirror
 * `core/src/analytics/devtime/{tasks,metrics}.rs`. `null` is absent, never zero. Corrections
 * (`join`, `split`, `rename`) are stored apart from the inference and are never overwritten by it.
 */

export type Confidence = "exact" | "inferred";
export type OverrideKind = "join" | "split" | "rename";
export const OVERRIDE_KINDS: OverrideKind[] = ["join", "split", "rename"];

export interface TimeMetrics {
  active_ms: number; useful_ms: number; rework_ms: number; avoidable_ms: number;
  /** n: the spans behind the figures. */
  cases: number;
  inferred_share: number | null;
  confidence: Confidence;
  avoidable_fraction: number | null;
  flow_efficiency: number | null;
}
export interface WeekRow extends TimeMetrics { week: string }
export interface ProjectMetricsRow extends TimeMetrics { project_id: string }
export interface TimeReport { aggregate: TimeMetrics; weeks: WeekRow[]; projects: ProjectMetricsRow[] }

export interface FirstPassRow {
  model: string; agent_type: string; effort: string;
  n: number; passed: number; failed: number; not_measured: number;
  first_pass: number | null;
}

export type Opened = "start" | "hard" | "soft" | "split";
export interface TaskMetrics {
  active_ms: number; useful_ms: number; rework_ms: number; avoidable_ms: number; spans: number;
  inferred_share: number | null; avoidable_fraction: number | null; flow_efficiency: number | null;
}
/** One bar of the gantt. `lanes` are `main`, `bg:<id>`, `agent:<id>`. */
export interface TaskSpan { lane: string; kind: string; started_ms: number; ended_ms: number; waste: string | null; confidence: Confidence }
export interface DevtimeTask {
  session_id: string; first_seq: number; last_seq: number;
  started_ms: number; ended_ms: number;
  name: string | null; opened: Opened; confidence: Confidence; score: number;
  metrics: TaskMetrics;
  spans: TaskSpan[];
}
export interface InferencePrecision { proposed: number; joined: number; missed: number; precision: number | null; recall: number | null }
export interface DevtimeTasks { tasks: DevtimeTask[]; precision: InferencePrecision }

export interface DevtimeMetrics { time: TimeReport; first_pass: FirstPassRow[] }

/** The short per-project summary: the biggest leaks, by rule. */
export interface LeakSummaryRow { rule_id: string; lever: string; cases: number; cost_ms: number }

function scoped(projectId: string | undefined): string {
  return projectId === undefined ? "/analytics/devtime" : `/projects/${encodeURIComponent(projectId)}/analytics/devtime`;
}

export function devtimeMetricsPath(projectId: string | undefined, days: AnalyticsDays): string {
  return `${scoped(projectId)}/metrics?days=${days}`;
}
export function devtimeTasksPath(projectId: string | undefined, days: AnalyticsDays): string {
  return `${scoped(projectId)}/tasks?days=${days}`;
}
export function devtimeOverridePath(sessionId: string): string {
  return `/analytics/devtime/tasks/${encodeURIComponent(sessionId)}/overrides`;
}

export function useDevtimeMetrics(projectId: string | undefined, days: AnalyticsDays, enabled = true) {
  return useQuery({
    queryKey: ["analytics", "devtime-metrics", projectId ?? "", days],
    queryFn: () => apiFetch<DevtimeMetrics>(devtimeMetricsPath(projectId, days)),
    enabled,
  });
}

export function useDevtimeTasks(projectId: string | undefined, days: AnalyticsDays, enabled = true) {
  return useQuery({
    queryKey: ["analytics", "devtime-tasks", projectId ?? "", days],
    queryFn: () => apiFetch<DevtimeTasks>(devtimeTasksPath(projectId, days)),
    enabled,
  });
}

export interface OverrideInput { sessionId: string; turnSeq: number; kind: OverrideKind; name?: string | null; remove?: boolean }

/** Saves (or removes) one correction, then re-reads the tasks: the metrics follow at once. */
export function useTaskOverride() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ sessionId, turnSeq, kind, name, remove }: OverrideInput) =>
      apiFetch<{ ok: true }>(devtimeOverridePath(sessionId), {
        method: remove === true ? "DELETE" : "PUT",
        body: JSON.stringify({ turn_seq: turnSeq, kind, name: name ?? null }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["analytics", "devtime-tasks"] });
      void queryClient.invalidateQueries({ queryKey: ["analytics", "devtime-metrics"] });
    },
  });
}

/** What the owner may attribute a leak to; the inferred cause is overridden by this (spec §5). */
export const CAUSES = ["spec_gap", "scope_creep", "gate_skip", "infra", "taste"] as const;
export type Cause = (typeof CAUSES)[number];

/** Share of the bar a span fills in `[from, to]`, in percent (clamped). */
export function barBox(span: { started_ms: number; ended_ms: number }, from: number, to: number): { left: number; width: number } {
  const total = Math.max(to - from, 1);
  const left = Math.min(Math.max((span.started_ms - from) / total, 0), 1);
  const right = Math.min(Math.max((span.ended_ms - from) / total, 0), 1);
  return { left: left * 100, width: Math.max((right - left) * 100, 0.5) };
}

/** Lanes in a stable order: `main` first, then the rest by name. */
export function laneOrder(spans: TaskSpan[]): string[] {
  const lanes = [...new Set(spans.map((span) => span.lane))];
  return lanes.sort((a, b) => (a === "main" ? -1 : b === "main" ? 1 : a.localeCompare(b)));
}
