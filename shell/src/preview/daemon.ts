import { PREVIEW_WAITING_ITEMS_ENVELOPE, previewWaitingHandled } from "./waiting-items-fixture";
import type { ChatSummary } from "../data/chats";
import type { DeclarableGitOp, DeclarableOp, Landing, ShellRule } from "../data/project-policy";
import type { ProjectRepo, ReadOutcome } from "../data/project-github";
import type { TestsMapView } from "../data/project-tests-map";
import type { Agent } from "../data/agents";
import type { AreaRowView, AreaSummary, AreaView } from "../data/areas";
import type { Detected } from "../data/detect";
import type { Known } from "../data/knowledge";
import type { ThemeDetail, ThemeMember, ThemeRow, ThemeState } from "../data/themes";
import type { LoadoutTool } from "../data/loadout-tools";
import type { ClassTally, JudgeResolveStatus, Resolution, JudgeStatus, JudgeVerdict } from "../data/autopilot";
import type { Concurrency, Job, JobDetail, JobItem, RunSearchResult } from "../data/fleet";
import type { MapImport, MapModule, ProjectMap } from "../data/project-map";
import type {
  InspectEntry,
  InspectMatch,
  ProjectRules,
} from "../data/projects";
import type { CalendarConfigView, EventOccurrence } from "../data/calendar";
import type { ChannelNotifyPolicy, FeedEntry, FeedSeen, FeedTimeline, NotifyPolicy, PendingNotification } from "../data/feed";
import type { ChannelIdentities, ChannelsReadout, ChannelTopics, PairingCode, PairingStatus } from "../data/channels";
import type { MachineSecret } from "../data/secrets";
import type { Branches } from "../data/project-git";
import type { ProjectReadings } from "../data/project-readings";
import type { AnalyticsDays, AnalyticsReport, QuotaHistory } from "../data/analytics";
import type {
  ActionPairs,
  DevtimeDay,
  DevtimeOverview,
  ModelTokens,
  PromotionReport,
  ShadowItem,
  ShadowPage,
} from "../data/devtime";
import type { PipelineReport } from "../data/analytics-pipeline";
import type {
  ApiTokenSummary,
  BackupInfo,
  BudgetView,
  HealthReadout,
  KillSwitchState,
  PiiTallyRow,
  ProjectSummary,
  Proposal,
  QuotaBrakeView,
  SidecarState,
  StorageReport,
} from "../data/system";
import type { VoiceConfigView } from "../data/voice";
import type { SchemaNode } from "../settings/schema";
import type {
  NoteDetail,
  NoteLink,
  NotesGraph,
  OwnerNote,
  RelatedNote,
  TargetNote,
  WeeklyReview,
} from "../data/owner-notes";
import type { CaptureRequest } from "../data/captures";
import type { TeamAction, TeamRun, TeamRunView, TeamTrigger, TeamView } from "../data/teams";
import type { RunDetail, RunStop, RunTailChunk } from "../data/runs";
import { currentRunsStep, liveRuns } from "./runs-live";
import type { EmailConfigView, EmailDetail, QueuedEmail } from "../data/mail";
import type { VcsRequestSummary } from "../data/waiting";
import type { QuotaReport } from "../data/quota";
import type { AccountsResponse } from "../data/accounts";

/**
 * A núcleo made of fixtures, for looking at pages with.
 *
 * **Not part of the app and not a test.** Nothing under `src/` imports this;
 * the only thing that reaches it is `preview.html`, which only
 * `preview.vite.config.mjs` builds. It exists because a suite that passes and a
 * screen that reads well are different claims, and jsdom can only make the
 * first one — spacing, contrast, what a long name does to a table, whether the
 * eye lands where it should. Those need pixels.
 *
 * The fixtures are deliberately awkward rather than tidy: a department with
 * nobody in it, one with no ceiling at all, a specialist serving four
 * departments, a mission long enough to wrap, a task mid-flight. A preview
 * built out of a happy path shows a layout that has never been asked a
 * question.
 */

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
/** Fixed, because a screenshot taken twice should be the same screenshot. */
export const NOW = Date.parse("2026-08-24T09:41:00Z");

/** A `?days=` value as one of the three windows the núcleo serves, 30 otherwise. Local on purpose: this file imports only types from `data/`. */
function windowDays(raw: string | null): number {
  return raw === "7" || raw === "30" || raw === "90" ? Number(raw) : 30;
}

/** `days` UTC days ending on the preview's today, oldest first. */
function previewDays(days: number): string[] {
  const end = Date.parse(`${new Date(NOW).toISOString().slice(0, 10)}T00:00:00Z`);
  return Array.from({ length: days }, (_, index) =>
    new Date(end - (days - 1 - index) * 86_400_000).toISOString().slice(0, 10),
  );
}

const cents = (value: number) => Math.round(value * 100) / 100;

/** `GET /analytics` (projectId null) and `GET /projects/{id}/analytics`. Deterministic, never random. */
export function previewAnalytics(projectId: string | null, rawDays: string | null): AnalyticsReport {
  const days = windowDays(rawDays);
  const both = previewDays(days * 2);
  const list = both.slice(days);
  const last = days - 1;
  // The núcleo's labels for the reserved keys (core shapes): `Judge`, `Other projects`, `No project`.
  const keys =
    projectId === null
      ? [
          { key: "nucleos", label: "nucleos" },
          { key: "alpha", label: "alpha" },
          { key: "__none__", label: "No project" },
          { key: "__other__", label: "Other projects" },
          { key: "judge", label: "Judge" },
        ]
      : [
          { key: "worktree", label: "worktree" },
          { key: "shadow", label: "shadow" },
          { key: "council", label: "council" },
          { key: "judge", label: "Judge" },
        ];
  const wave = (day: number, key: number) => ((day * 7 + key * 3) % 5) / 4;
  const costSeries = list.map((day, index) => ({
    day,
    partial: index === last,
    by: keys.map((key, k) => ({
      key: key.key,
      measured_usd: key.key === "judge" ? cents(0.08 * wave(index, k)) : cents(1.6 * wave(index, k)),
      estimated_usd: k === 0 && index % 9 === 0 ? 0.4 : 0,
    })),
  }));
  const sumCost = (pick: (part: { key: string; measured_usd: number; estimated_usd: number }) => number) =>
    cents(costSeries.reduce((total, point) => total + point.by.reduce((s, part) => s + pick(part), 0), 0));
  const measured = sumCost((part) => (part.key === "judge" ? 0 : part.measured_usd));
  const judge = sumCost((part) => (part.key === "judge" ? part.measured_usd : 0));
  const estimated = sumCost((part) => part.estimated_usd);
  const estimatedRuns = costSeries.filter((point) => point.by[0].estimated_usd > 0).length;

  const tokenSeries = list.map((day, index) => {
    const quiet = index % 5 === 4;
    return {
      day,
      partial: index === last,
      input: quiet ? 0 : 20_000 + index * 300,
      cache_read: quiet ? 0 : 120_000,
      cache_creation: quiet ? 0 : 8_000,
      output: quiet ? 0 : 6_000,
    };
  });
  const sumTokens = (pick: (point: (typeof tokenSeries)[number]) => number) =>
    tokenSeries.reduce((total, point) => total + pick(point), 0);
  const input = sumTokens((point) => point.input);
  const cacheRead = sumTokens((point) => point.cache_read);
  const cacheCreation = sumTokens((point) => point.cache_creation);

  const gateSeries = list.map((day, index) => ({
    day,
    partial: index === last,
    passed: (index % 4) + 1,
    failed: index % 7 === 0 ? 1 : 0,
    errored: index % 11 === 0 ? 1 : 0,
    no_gate: index % 3 === 0 ? 1 : 0,
    other: index === 3 ? 1 : 0,
  }));
  const sumGate = (pick: (point: (typeof gateSeries)[number]) => number) =>
    gateSeries.reduce((total, point) => total + pick(point), 0);
  const passed = sumGate((point) => point.passed);
  const failed = sumGate((point) => point.failed);
  const errored = sumGate((point) => point.errored);
  const noGate = sumGate((point) => point.no_gate);
  const other = sumGate((point) => point.other);
  const completed = passed + failed + errored + noGate + other;

  const landedSeries = list.map((day, index) => ({ day, partial: index === last, landed: index % 3 === 0 ? 1 : 0 }));
  const landed = landedSeries.reduce((total, point) => total + point.landed, 0);

  return {
    scope: projectId === null ? "global" : "project",
    project_id: projectId,
    days,
    timezone: "UTC",
    now: new Date(NOW).toISOString().replace(/\.\d{3}Z$/, "Z"),
    window: { from: list[0], to: list[last] },
    previous: { from: both[0], to: both[days - 1] },
    counted: { modes: "all" },
    cost: {
      total: { measured_usd: measured, estimated_usd: estimated, judge_usd: judge, runs: completed, estimated_runs: estimatedRuns },
      previous: { measured_usd: cents(measured * 0.7), estimated_usd: 0, judge_usd: cents(judge * 0.9), runs: 40, estimated_runs: 0 },
      series: costSeries,
      by_label: projectId === null ? "project" : "mode",
      keys,
    },
    tokens: {
      total: {
        input,
        cache_read: cacheRead,
        cache_creation: cacheCreation,
        output: sumTokens((point) => point.output),
        measured_sessions: tokenSeries.filter((point) => point.input > 0).length * 2,
        unmeasured_runs: 3,
        cache_hit_ratio: cacheRead / (input + cacheRead + cacheCreation),
      },
      previous: {
        input: Math.round(input * 1.2),
        cache_read: cacheRead,
        cache_creation: cacheCreation,
        output: 5_000 * days,
        measured_sessions: days,
        unmeasured_runs: 0,
        cache_hit_ratio: 0.55,
      },
      series: tokenSeries,
    },
    throughput: {
      total: { runs_completed: completed, passed, failed, errored, no_gate: noGate, other },
      previous: { runs_completed: 40, passed: 30, failed: 4, errored: 1, no_gate: 5, other: 0 },
      series: gateSeries,
      by_mode:
        projectId === null
          ? [
              { mode: "worktree", runs_completed: passed },
              { mode: "shadow", runs_completed: failed + errored + noGate },
              { mode: "relay_v2", runs_completed: other },
            ]
          : [{ mode: "worktree", runs_completed: completed }],
      in_flight: 2,
    },
    delivered: {
      // An integer median (the núcleo's `median_of`), sent as a float: 47, never 47.5.
      total: { landed, timed: Math.max(landed - 1, 0), median_minutes: landed > 1 ? 47 : null },
      previous: { landed: Math.max(landed - 2, 0), timed: Math.max(landed - 2, 0), median_minutes: 61 },
      series: landedSeries,
    },
    top_runs: Array.from({ length: 10 }, (_, n) => ({
      run_id: 4100 + n,
      machine_id: "m-here",
      local: true,
      // Globally, one run with no project: `project_id` is nullable in the núcleo's shape.
      project_id: projectId ?? (n === 7 ? null : n % 2 === 0 ? "nucleos" : "alpha"),
      mode: n % 3 === 0 ? "shadow" : "worktree",
      completed_at: `${list[Math.max(last - n * 2, 0)]}T1${n}:05:00Z`,
      cost_usd: cents(3.2 - n * 0.27),
      cost_is_estimated: n === 4,
    })),
  };
}

/**
 * `GET /analytics/pipeline` (projectId null) and `GET /projects/{id}/analytics/pipeline`: every block
 * populated, the newer fields included, and in the global view one project red now (in `bisect`
 * with a culprit) so the red-now card can be photographed. A project's view is green.
 */
export function previewPipeline(projectId: string | null, rawDays: string | null): PipelineReport {
  const days = windowDays(rawDays);
  const both = previewDays(days * 2);
  const list = both.slice(days);
  const last = days - 1;
  const partial = (index: number) => index === last;
  const wave = (day: number, key: number) => (day * 7 + key * 3) % 5;
  const red = projectId === null;
  const dist = (p50: number, p95: number, n: number) => ({ p50, p95, n });
  const dailyLanding = list.map((day, index) => {
    const total = index % 6 === 5 ? 0 : 2 + wave(index, 1);
    return { day, partial: partial(index), total, bad: total === 0 ? 0 : wave(index, 2) % 2 };
  });
  const total = dailyLanding.reduce((sum, point) => sum + point.total, 0);
  const bad = dailyLanding.reduce((sum, point) => sum + point.bad, 0);
  const redSeconds = list.map((_, index) => (red && index % 9 === 3 ? 1800 + index * 60 : 0));
  return {
    scope: red ? "global" : "project",
    project_id: projectId,
    days,
    timezone: "UTC",
    now: new Date(NOW).toISOString().replace(/\.\d{3}Z$/, "Z"),
    window: { from: list[0], to: list[last] },
    previous: { from: both[0], to: both[days - 1] },
    history: {
      postgate_since: new Date(NOW - 20 * 86_400_000).toISOString().replace(/\.\d{3}Z$/, "Z"),
      slots_since: new Date(NOW - 12 * 86_400_000).toISOString().replace(/\.\d{3}Z$/, "Z"),
    },
    landing: {
      total,
      prev_total: Math.max(0, total - 7),
      wait_s: dist(95, 410, total),
      wait_s_machine: dist(40, 220, total),
      run_s: dist(300, 1260, total),
      status_mix: { succeeded: total - bad - 2, failed: bad, escalated: 1, blocked: 1, cancelled: 1, other: 0 },
      unexecutable: 1,
      bad_share: bad / total,
      prev_bad_share: 0.18,
      failure_buckets: { conflict: 2, gate: 3, blocked: 1, interrupted: 1, other: 0 },
      daily: dailyLanding,
      conflicts: { count: 3, rate: 0.12, auto_resolved: 2, settled_otherwise: 1, work_lost: { nothing: 2, lost: 1 } },
      owner_blocked: { count: 2, oldest_age_s: 86_400, median_age_s: 7_200 },
    },
    gate: {
      pass_rate: 0.86,
      prev_pass_rate: 0.9,
      terminal: 41,
      first_pass_rate: 0.74,
      retry_share: 0.26,
      duration_ms_daily: list.map((day, index) => ({
        day,
        partial: partial(index),
        p50: index % 6 === 5 ? null : 180_000 + wave(index, 3) * 12_000,
        n: index % 6 === 5 ? 0 : 3 + wave(index, 4),
      })),
      most_red: [
        { group: "core", red: 6, terminal: 20, rate: 0.3 },
        { group: "shell", red: 3, terminal: 18, rate: 0.17 },
        { group: "sidecars", red: 1, terminal: 12, rate: 0.08 },
      ],
      legacy_runs: 4,
      flaky: [
        { project_id: "alpha", group: "core", observed: 12, flaky: 3, rate: 0.25, suspect: true },
        { project_id: "alpha", group: "shell", observed: 9, flaky: 1, rate: 0.11, suspect: false },
      ],
      cache: { hit_rate: 0.38, prev_hit_rate: 0.31 },
      bypass: { observed: 5, verify_units: 41, ratio: 0.12 },
    },
    postgate: {
      red_now: red,
      red_since: red ? new Date(NOW - 3 * 3_600_000).toISOString().replace(/\.\d{3}Z$/, "Z") : null,
      red_phase: red ? "bisect" : null,
      red_groups: red ? ["core"] : [],
      culprit_sha: red ? "a1b2c3d4e5f6" : null,
      red_s_in_window: redSeconds.reduce((sum, seconds) => sum + seconds, 0),
      prev_red_s: red ? 5_400 : 0,
      red_events: red ? 4 : 0,
      reverts: red ? 1 : 0,
      per_project: red
        ? [
            { project_id: "alpha", red_now: true, red_s: 14_400 },
            { project_id: "bravo", red_now: false, red_s: 2_100 },
          ]
        : [],
      red_s_daily: list.map((day, index) => ({ day, partial: partial(index), red_s: redSeconds[index] })),
    },
    jobs: {
      total: 18,
      completed: 13,
      failed: 2,
      interrupted: 1,
      live: 2,
      completion_rate: 13 / 16,
      prev_completion_rate: 0.7,
      duration_s: dist(1_500, 5_400, 16),
      daily: list.map((day, index) => ({
        day,
        partial: partial(index),
        created: wave(index, 5) % 3,
        completed: wave(index, 6) % 3,
      })),
      stuck: {
        age_over_lifetime: 1,
        dry_rounds_at_limit: 0,
        rounds_exhausted: 1,
        gate_retry_loop: 1,
        item_stuck: 0,
        jobs: [
          { id: 21, project_id: "alpha" },
          { id: 19, project_id: "bravo" },
        ],
      },
      waiting: {
        by_reason: { slot: 2, budget: 0, quota: 1, disk: 0, excluded: 0, "kill-switch": 0, attention: 1, other: 0 },
        jobs: [
          { id: 40, project_id: "bravo" },
          { id: 58, project_id: "bravo" },
        ],
      },
    },
    autopilot: {
      classifier: [
        { action_class: "git_push", n: 24, agree: 0.96, pending: 1 },
        { action_class: "file_write", n: 80, agree: 0.99, pending: 0 },
        { action_class: "shell_exec", n: 6, agree: null, pending: 6 },
      ],
      judge: {
        n: 30,
        reviewed: 22,
        latency_ms: dist(2_400, 6_100, 30),
        input_tokens: 184_000,
        cost_usd: 1.42,
        error_rate: 0.03,
        enforced_share: 0.4,
        agree: 0.91,
        basis: "band",
        unit: "action",
      },
      refused_actions: { total: 5, by_status: { denied: 3, expired: 2 } },
    },
    pressure: {
      at_limit_share: 0.22,
      prev_at_limit_share: 0.15,
      peak_in_use: 4,
      prev_peak_in_use: 3,
      limit: 4,
      daily_p95: list.map((day, index) => ({
        day,
        partial: partial(index),
        in_use: index < 4 ? null : 2 + (index % 3),
      })),
      daily: list.map((day, index) => ({
        day,
        partial: partial(index),
        avg_in_use: index < 4 ? null : 1 + wave(index, 7) / 4,
        max_in_use: index < 4 ? null : 2 + (index % 3),
      })),
      slot_wait_share: 0.18,
      slot_wait_share_is_lower_bound: true,
    },
  };
}

/** `GET /analytics/quota`: a history that began five days ago, one stale reading among them. */
export function previewQuotaHistory(rawDays: string | null): QuotaHistory {
  const days = windowDays(rawDays);
  const start = NOW - 5 * 86_400_000;
  const at = (hours: number) => new Date(start + hours * 3_600_000).toISOString().replace(/\.\d{3}Z$/, "Z");
  const fiveHour = [0.12, 0.41, 0.08, 0.66, 0.3, 0.92, 0.18];
  const sevenDay = [0.2, 0.31, 0.38, 0.47, 0.55];
  return {
    days,
    timezone: "UTC",
    since: at(0),
    series: [
      {
        machine_id: "",
        provider: "anthropic",
        window: "5h",
        fidelity: "official",
        points: [0, 6, 12, 30, 54, 80, 101].map((hours, index) => ({
          at: at(hours),
          used_fraction: fiveHour[index],
          resets_at: at(hours + 5),
          stale: index === 4,
        })),
      },
      {
        machine_id: "",
        provider: "anthropic",
        window: "7d",
        fidelity: "official",
        points: [0, 24, 48, 72, 101].map((hours, index) => ({
          at: at(hours),
          used_fraction: sevenDay[index],
          resets_at: null,
          stale: false,
        })),
      },
    ],
  };
}

/** `GET /analytics/devtime/actions`: one pair short of promotion (human review missing), one live. */
export function previewActionPairs(): ActionPairs {
  const report: PromotionReport = {
    action_eligible: true, wilson_lower: 0.71, n_resolved: 14, n_sessions: 7, days_covered: 10, sample_ok: true,
    hit_rate: 0.82, mean_hit_cost_ms: 4200, shadow_approved: true, avoidable_now: 0.1, avoidable_prev: 0.18,
    regression_ok: true, human_marks: 2, human_rate: 0.5, human_ok: false, ready: false,
    median_hit_cost_ms: 3800, suppress_rate: 0.12, ignored: 1,
  };
  return {
    pairs: [
      { action: "inject", rule_id: "A1", mode: "shadow", since: null, changed_by: null, report },
      {
        action: "propose", rule_id: "B2", mode: "live", since: "2026-10-20T09:00:00Z", changed_by: "owner",
        report: { ...report, human_marks: 6, human_rate: 0.9, human_ok: true, ready: true },
      },
    ],
  };
}

/** `GET /analytics/devtime/actions/shadow`: a fire with an outcome, a fire awaiting one, and a suppression. */
export function previewShadowPage(action: string | null, rule: string | null): ShadowPage {
  const items: ShadowItem[] = [
    {
      id: 3, action: "inject", rule_id: "A1", project_id: "alpha", decision: "fire", suppress_reason: null,
      template_id: "tpl_reread", params: { file: "src/main.rs", limit: 3 }, decided_at: "2026-10-29T10:00:00Z",
      outcome_state: "resolved", outcome: "hit", human_verdict: "useful",
    },
    {
      id: 2, action: "inject", rule_id: "A1", project_id: "alpha", decision: "fire", suppress_reason: null,
      template_id: "tpl_reread", params: {}, decided_at: "2026-10-29T08:30:00Z",
      outcome_state: "pending", outcome: null, human_verdict: null,
    },
    {
      id: 1, action: "inject", rule_id: "A1", project_id: "beta", decision: "suppress", suppress_reason: "budget",
      template_id: "tpl_reread", params: {}, decided_at: "2026-10-28T16:00:00Z",
      outcome_state: "none", outcome: null, human_verdict: null,
    },
  ];
  return {
    items: items.filter((entry) => (action === null || entry.action === action) && (rule === null || entry.rule_id === rule)),
    next_cursor: null,
  };
}

/**
 * `GET /analytics/devtime` (projectId null) and `GET /projects/{id}/analytics/devtime`: the owner's own
 * Claude Code sessions, filled in. Weekends are quiet, the last day is partial, and the findings
 * disclosure stays closed so `/findings` is never asked. Rates sit in 0..1 and the previous period is a
 * little worse than this one, so every delta renders.
 */
export function previewDevtime(projectId: string | null, rawDays: string | null): DevtimeOverview {
  const days = windowDays(rawDays);
  const both = previewDays(days * 2);
  const list = both.slice(days);
  const last = days - 1;
  const round = (value: number) => Math.round(value);
  const series: DevtimeDay[] = list.map((day, index) => {
    const weekday = new Date(`${day}T00:00:00Z`).getUTCDay();
    const quiet = weekday === 0 || weekday === 6;
    const partial = index === last;
    const active = round((quiet ? 25 * MINUTE : 150 * MINUTE + ((index * 37) % 11) * 9 * MINUTE) * (partial ? 0.45 : 1));
    const rework = round(active * (0.06 + (index % 4) * 0.015));
    const avoidable = round(active * (0.03 + (index % 3) * 0.01));
    const turns = round(active / (3.5 * MINUTE));
    return {
      day,
      partial,
      active_ms: active,
      wasted_ms: rework + avoidable,
      by_kind: {
        model: round(active * 0.42),
        tool: round(active * 0.28),
        subagent: round(active * 0.2),
        wait_background: round(active * 0.06),
        wait_machine: active - round(active * 0.42) - round(active * 0.28) - round(active * 0.2) - round(active * 0.06),
      },
      by_waste: { useful: active - rework - avoidable, rework, avoidable },
      turns,
      interrupted: round(turns * 0.07),
      corrections: round(turns * 0.12),
      cost_usd: cents(active / HOUR * 5.4),
    };
  });
  const sum = (pick: (point: DevtimeDay) => number) => series.reduce((total, point) => total + pick(point), 0);
  const active = sum((point) => point.active_ms);
  const wasted = sum((point) => point.wasted_ms);
  const turns = sum((point) => point.turns);
  const cost = cents(sum((point) => point.cost_usd ?? 0));
  const previousActive = round(active * 0.88);
  const previousWasted = round(wasted * 1.25);
  const previousTotals = {
    active_ms: previousActive,
    wasted_ms: previousWasted,
    waste_ratio: cents(previousWasted / previousActive),
    interruption_rate: 0.09,
    correction_rate: 0.15,
  };
  const model = (name: string, effort: string, share: number, price: number): ModelTokens => {
    const messages = round(turns * share * 3.2);
    const costUsd = cents(cost * share * price);
    return {
      model: name,
      effort,
      input: round(messages * 410),
      cache_read: round(messages * 52_000),
      cache_creation: round(messages * 3_100),
      output: round(messages * 640),
      messages,
      cost_usd: costUsd,
      cost_low: cents(costUsd * 0.93),
      cost_high: costUsd,
    };
  };
  const byModel = [
    model("claude-opus-4-7", "high", 0.55, 1.1),
    model("claude-sonnet-5-5", "medium", 0.35, 0.8),
    model("claude-haiku-4-5", "low", 0.1, 0.5),
  ];
  const tokenCost = cents(byModel.reduce((total, row) => total + (row.cost_usd ?? 0), 0));
  const ruleMs = [
    { rule_id: "A1", level: "base", waste: "rework", lever: "spec_gap", share: 0.34, findings: 9 },
    { rule_id: "B4", level: "base", waste: "avoidable", lever: "tooling", share: 0.22, findings: 6 },
    { rule_id: "C2", level: "cross", waste: "rework", lever: "context", share: 0.14, findings: 3 },
  ];
  return {
    scope: projectId === null ? "global" : "project",
    project_id: projectId,
    days: days as AnalyticsDays,
    timezone: "UTC",
    now: new Date(NOW).toISOString().replace(/\.\d{3}Z$/, "Z"),
    window: { from: list[0], to: list[last] },
    previous: { from: both[0], to: both[days - 1] },
    quality: {
      ingest_enabled: true,
      last_cycle_at: new Date(NOW - 6 * MINUTE).toISOString().replace(/\.\d{3}Z$/, "Z"),
      unmapped_sessions_last_cycle: 1,
      skipped_daemon_sessions_last_cycle: 4,
      sessions: round(days * 2.6),
      dirty_sessions: 2,
      unruled_sessions: 3,
    },
    days_series: series,
    totals: {
      active_ms: active,
      wasted_ms: wasted,
      waste_ratio: cents(wasted / active),
      interruption_rate: 0.07,
      correction_rate: 0.12,
      wait_human_ms: round(active * 0.31),
      idle_ms: round(active * 0.47),
      inferred_waste_ms: round(wasted * 0.4),
      turns,
      correction_coverage: 0.86,
      previous: previousTotals,
    },
    waste_by_rule: ruleMs.map(({ share, ...rule }) => ({ ...rule, ms: round(wasted * share) })),
    waste_by_lever: [
      { lever: "spec_gap", ms: round(wasted * 0.34) },
      { lever: "tooling", ms: round(wasted * 0.22) },
      { lever: "context", ms: round(wasted * 0.14) },
    ],
    tokens: {
      by_model: byModel,
      cache_hit_ratio: 0.94,
      cost_usd: tokenCost,
      cost_low: cents(tokenCost * 0.93),
      cost_high: tokenCost,
      cost_estimated: true,
      prices_as_of: "2026-08-20",
      unpriced_models: [],
      dropped_prices: [],
      price_refresh: { at: new Date(NOW - 3 * HOUR).toISOString().replace(/\.\d{3}Z$/, "Z"), ok: true, prices_as_of: "2026-08-20", problems: [] },
      previous: { cost_usd: cents(tokenCost * 0.9), cache_hit_ratio: 0.92 },
    },
    tool_failures: previewToolFailures(days),
    turn_classes: previewTurnClasses(days, projectId),
    unexplained: previewUnexplained(days, projectId),
    agents: previewAgents(days),
  };
}

/**
 * Metric 9: per-call-class efficiency, scaled by the window. Each class's
 * `unexplained_turns` counts that class's items in `previewUnexplained`, so the two blocks agree.
 */
function previewTurnClasses(days: number, projectId: string | null): NonNullable<DevtimeOverview["turn_classes"]> {
  const scale = (value: number) => Math.max(0, Math.round(value * days / 30));
  const slowItems = previewUnexplained(days, projectId).items;
  const rows: [string, number | null, number | null, number, number, number, number, number][] = [
    // token, min, max, turns, calls per turn, median ms, mean ms, explained share
    ["c0", 0, 0, scale(70), 0, 25_000, 32_000, 0],
    ["c1", 1, 5, scale(160), 3, 140_000, 175_000, 0.08],
    ["c2", 6, 20, scale(90), 11, 360_000, 420_000, 0.15],
    ["c3", 21, null, scale(35), 34, 900_000, 1_080_000, 0.05],
  ];
  const classes = rows.map(([turn_class, min_calls, max_calls, turns, perTurn, median, mean, share]) => {
    const slow = slowItems.filter((item) => item.turn_class === turn_class).length;
    const calls = turns * perTurn;
    const active_ms = turns * mean;
    const explained_ms = Math.round(active_ms * share);
    return {
      turn_class, min_calls, max_calls, turns, calls, active_ms, explained_ms,
      explained_ratio: active_ms === 0 ? null : Math.round((explained_ms / active_ms) * 10_000) / 10_000,
      median_active_ms: median,
      ms_per_call: calls === 0 ? null : Math.round(active_ms / calls),
      unexplained_turns: slow,
    };
  });
  return { turns: classes.reduce((sum, row) => sum + row.turns, 0), classes };
}

/**
 * Metric 9: the slow turns no rule explains, within the window. A project view keeps the `nucleos`
 * seeds under its own id. Projects only, never a session id, a worktree, a prompt or a path.
 */
function previewUnexplained(days: number, projectId: string | null): NonNullable<DevtimeOverview["unexplained"]> {
  const at = (daysAgo: number, hour: number) => {
    const day = new Date(NOW - daysAgo * 24 * HOUR);
    day.setUTCHours(hour, 17, 4, 0);
    return day.toISOString();
  };
  const seeds: [string, number, number, string, number, number, number, number][] = [
    // project, days ago, hour, class, calls, active ms, explained ms, class median ms
    ["nucleos", 1, 10, "c3", 48, 3_600_000, 120_000, 900_000],
    ["site", 2, 15, "c2", 14, 1_500_000, 0, 360_000],
    ["nucleos", 4, 9, "c1", 4, 720_000, 60_000, 140_000],
    ["nucleos", 6, 14, "c2", 9, 1_260_000, 90_000, 360_000],
    ["site", 11, 11, "c1", 2, 540_000, 0, 140_000],
    ["nucleos", 19, 16, "c1", 5, 480_000, 0, 140_000],
    ["nucleos", 25, 13, "c3", 30, 2_900_000, 0, 900_000],
  ];
  const items = seeds
    .filter(([project, daysAgo]) => daysAgo < days && (projectId === null || project === "nucleos"))
    .map(([project, daysAgo, hour, turn_class, calls, active_ms, explained_ms, class_median_ms]) => {
      const started_at = at(daysAgo, hour);
      return { project_id: projectId ?? project, day: started_at.slice(0, 10), started_at, turn_class, calls, active_ms, explained_ms, class_median_ms };
    })
    .sort((a, b) => b.active_ms - a.active_ms);
  const mediansFrom = new Date(NOW - Math.max(days, 30) * 24 * HOUR).toISOString().slice(0, 10);
  return {
    turns: items.length,
    active_ms: items.reduce((sum, item) => sum + item.active_ms, 0),
    criteria: { median_multiple: 3, min_turn_ms: 300_000, max_explained_fraction: 0.2, min_class_turns: 10, medians_from: mediansFrom },
    items,
  };
}

/**
 * Metric 7, scaled by the window: programs only, never a path, an argument, a
 * worktree or a session.
 */
function previewToolFailures(days: number): NonNullable<DevtimeOverview["tool_failures"]> {
  const scale = (value: number) => Math.max(0, Math.round(value * days / 30));
  const rate = (failures: number, attempts: number) => (attempts === 0 ? null : Math.round((failures / attempts) * 10_000) / 10_000);
  const rows: [string, string | null, number, number, string | null][] = [
    ["Bash", "cargo test", scale(180), scale(22), "exit_nonzero"],
    ["Edit", null, scale(240), scale(9), "edit_not_found"],
    ["Bash", "git", scale(130), scale(4), "hook_block"],
    ["Bash", "npm", scale(60), scale(5), "exit_nonzero"],
    ["Bash", "cargo build", scale(40), scale(3), "exit_75"],
    ["Read", null, scale(310), scale(2), "tool_error"],
    ["__other__", null, scale(45), 0, null],
  ];
  const by_tool = rows.map(([tool_name, cmd_program, attempts, failures, top]) => ({
    tool_name, cmd_program, attempts, failures, failure_rate: rate(failures, attempts),
    top_error_class: failures > 0 ? top : null,
  }));
  const attempts = by_tool.reduce((sum, row) => sum + row.attempts, 0);
  const failures = by_tool.reduce((sum, row) => sum + row.failures, 0);
  const classes = new Map<string, number>();
  for (const row of by_tool) {
    if (row.top_error_class !== null) classes.set(row.top_error_class, (classes.get(row.top_error_class) ?? 0) + row.failures);
  }
  const by_error_class = [...classes.entries()]
    .map(([error_class, count]) => ({ error_class, failures: count }))
    .sort((a, b) => b.failures - a.failures || a.error_class.localeCompare(b.error_class));
  return {
    attempts, failures, failure_rate: rate(failures, attempts),
    interrupted: scale(7), unresolved: scale(2), by_error_class, by_tool,
  };
}

/**
 * Metric 10, scaled by the window: agent types, roles and counts only, never a
 * session, an agent id, a worktree, a prompt or a path. Totals are the rows'
 * sums; a rate with no denominator is `null`.
 */
function previewAgents(days: number): NonNullable<DevtimeOverview["agents"]> {
  const scale = (value: number) => Math.max(0, Math.round(value * days / 30));
  const rate = (part: number, whole: number) => (whole === 0 ? null : Math.round((part / whole) * 10_000) / 10_000);
  // [type, role, ok, failed, interrupted, passed, checkFailed, unruled, median_ms]
  const rows: [string, "implementer" | "reviewer" | null, number, number, number, number, number, number, number][] = [
    ["wf-executor", "implementer", scale(34), scale(4), scale(2), scale(24), scale(8), scale(3), 240_000],
    ["Explore", null, scale(48), scale(3), scale(1), 0, 0, scale(6), 90_000],
    ["code-reviewer", "reviewer", scale(12), scale(1), 0, 0, 0, scale(2), 150_000],
    ["general-purpose", "implementer", scale(9), scale(2), scale(1), scale(5), scale(3), scale(1), 360_000],
  ];
  const by_type = rows.map(([agent_type, role, ok, failed, interrupted, passed, checkFailed, unruled, median]) => {
    const attempts = ok + failed + interrupted;
    const checked = Math.min(passed + checkFailed, Math.max(0, attempts - unruled));
    const pass = Math.min(passed, checked);
    const verified = { passed: pass, failed: checked - pass, not_measured: Math.max(0, attempts - checked - unruled),
                       unruled: Math.min(unruled, attempts) };
    return {
      agent_type, role, attempts, ms: attempts * median, median_ms: attempts === 0 ? null : median,
      outcome: { ok, failed, interrupted, other: 0 }, verified,
      failure_rate: rate(failed, attempts), pass_rate: rate(verified.passed, verified.passed + verified.failed),
    };
  });
  // The daemon's order: most attempts first, ties by agent_type in byte (not locale) order.
  by_type.sort((a, b) => b.attempts - a.attempts || (a.agent_type < b.agent_type ? -1 : a.agent_type > b.agent_type ? 1 : 0));
  const sum = (pick: (row: (typeof by_type)[number]) => number) => by_type.reduce((total, row) => total + pick(row), 0);
  const outcome = { ok: sum((r) => r.outcome.ok), failed: sum((r) => r.outcome.failed),
                    interrupted: sum((r) => r.outcome.interrupted), other: 0 };
  const verified = { passed: sum((r) => r.verified.passed), failed: sum((r) => r.verified.failed),
                     not_measured: sum((r) => r.verified.not_measured), unruled: sum((r) => r.verified.unruled) };
  const attempts = sum((r) => r.attempts);
  return {
    attempts, ms: sum((r) => r.ms), outcome, verified,
    failure_rate: rate(outcome.failed, attempts), pass_rate: rate(verified.passed, verified.passed + verified.failed),
    by_type,
  };
}

function ago(ms: number): string {
  return new Date(NOW - ms).toISOString();
}

/* Hundreds of open decisions, so the Waiting page is looked at where height matters. */
const OPEN_DECISIONS = Array.from({ length: 320 }, (_, i) => {
  const spec = i % 3 === 0;
  const group = i % 2 === 0 ? i % 5 : i % 40;
  return {
    id: `${spec ? "sq" : "dec"}-${i}`,
    origin: spec ? "spec_question" : "tree_decision",
    tree_id: spec ? null : `tree-${group}`,
    node_id: spec ? null : `node-${i}`,
    subject: spec ? `5f0c9a${group}` : `tree-${group}`,
    subject_title: spec ? `2026-12-01-invoice-export-${group}` : null,
    question:
      i % 7 === 0
        ? `The gate failed on branch b${i}\n${"vitest: expected true to be false\n".repeat(30)}`
        : `Question ${i}: should the export keep the old column order, or follow the new schema everywhere?`,
    at: ago((i + 1) * 3 * MINUTE),
    status: "open",
    kind: i % 11 === 0 ? "notice" : "decision",
    proposed_answer: i % 4 === 0 ? "Follow the new schema" : null,
  };
});

const HANDLED_DECISIONS = Array.from({ length: 120 }, (_, i) => ({
  id: `done-${i}`,
  tree_id: "tree-1",
  question: `Settled question ${i}`,
  at: ago((i + 1) * HOUR),
  status: "closed",
  closed_by: "rule:stale",
  closed_reason: "Branch already merged",
  closed_at: ago(i * HOUR),
}));

/* The council page's fixtures: one finished council with three seats and a verdict, one still deliberating. */
const COUNCIL_SEAT = (idx: number, ref: string, answer: string) => ({
  seat_idx: idx, kind: "model", ref, agent_id: null, agent_name: null, role: null,
  steps: [{ round: 0, phase: "answer", run_id: 900700 + idx, status: "ok", error: null, answer, critique: null, changed: null, why: null }],
});
const COUNCILS = [
  { id: "11", created_at: ago(3 * HOUR), question: "Which of the two designs should the mail sync use: polling or push?", status: "done", rounds: 1, rounds_run: 1, current_round: 1, current_phase: "synthesis" },
  { id: "12", created_at: ago(9 * MINUTE), question: "Should the week's proposals be ranked before the morning digest?", status: "running", rounds: 2, rounds_run: 0, current_round: 1, current_phase: "critique" },
];
const COUNCIL_VIEW = {
  ...COUNCILS[0], stopped_early: false, error: null, chairman_kind: "model", chairman_ref: "opus", chairman_agent_id: null, chairman_agent_name: null,
  agreement: null, leaderboard: [], leaderboard_by_round: [], agreement_by_round: [], ballot_rounds: [], synthesis_run_id: null,
  synthesis: "Use push where the server offers it and fall back to polling every minute.", synthesis_structured: null, synthesis_status: "ok", anon_map: {},
  seats: [
    COUNCIL_SEAT(0, "opus", "Push, with a polling fallback."),
    COUNCIL_SEAT(1, "sonnet", "Polling is simpler and enough."),
    COUNCIL_SEAT(2, "haiku", "Push, because latency matters."),
  ],
};
const COUNCIL_CONFIG = { configured: true, default_rounds: 1, max_rounds: 3, roles: ["skeptic", "fact_checker"], default_roster: { chairman: { kind: "model", ref: "opus" }, members: [{ kind: "model", ref: "opus" }, { kind: "model", ref: "sonnet" }, { kind: "model", ref: "haiku" }] } };

/* -------------------------------------------------------- the departments -- */

function team(overrides: Partial<TeamView>): TeamView {
  return {
    id: "x",
    name: "X",
    mission: "",
    director_agent_id: "",
    max_rounds: 3,
    max_parallel: 2,
    budget_usd: 5,
    max_open_actions: 5,
    max_live_runs: 1,
    created_at: ago(90 * DAY),
    updated_at: ago(2 * DAY),
    members: [],
    grants: [],
    ...overrides,
  };
}

export const TEAMS: TeamView[] = [
  team({
    id: "financas",
    name: "Finance",
    mission:
      "Reconcile what the bank says with what the ledger says, chase the invoices nobody has paid, and be the one who notices before the accountant does.",
    director_agent_id: "controller",
    members: ["controller", "auditor", "researcher", "reviewer"],
    grants: [
      { kind: "send_email", mode: "propose" },
      { kind: "file_document", mode: "allow" },
    ],
    max_rounds: 4,
    max_parallel: 2,
    budget_usd: 5,
    max_open_actions: 5,
    max_live_runs: 1,
  }),
  team({
    id: "marketing",
    name: "Marketing",
    mission: "Write what goes out, and keep it sounding like one company rather than eleven.",
    director_agent_id: "editor",
    members: ["editor", "writer", "researcher", "reviewer"],
    grants: [
      { kind: "send_email", mode: "propose" },
      { kind: "calendar_event", mode: "propose" },
    ],
    max_rounds: 3,
    max_parallel: 3,
    budget_usd: 8,
    max_open_actions: 6,
    max_live_runs: 2,
  }),
  team({
    id: "vendas",
    name: "Sales",
    mission: "Answer the people who wrote in, and remember what was promised to whom.",
    director_agent_id: "closer",
    members: ["closer", "researcher", "writer"],
    grants: [{ kind: "send_email", mode: "allow" }],
    max_rounds: 3,
    max_parallel: 2,
    budget_usd: 3,
    max_open_actions: 8,
    max_live_runs: 2,
  }),
  team({
    id: "seguranca",
    name: "Security",
    /* No ceiling of its own — the one department where an armed routine can spend
       without bound, which is the case the interlock exists for. */
    budget_usd: null,
    mission: "Read what the scanners say, and decide which of it is actually true.",
    director_agent_id: "analyst",
    members: ["analyst", "reviewer"],
    grants: [],
    max_rounds: 6,
    max_parallel: 1,
    max_open_actions: 3,
    max_live_runs: 1,
  }),
  team({
    id: "informatica",
    name: "IT",
    mission: "Keep the machines patched and the backups restorable, and prove the second one.",
    director_agent_id: "sysadmin",
    /* `closer` directs Sales and serves here: until this line no director in
       the fixture served a second department, so two things were never drawn.
       `Who`'s accent ring and dashed outline together — leading one place and
       shared with another — and the catalogue's employment column showing both
       of its marks at once, which is the only case where `◉ 1 ● 1` means two
       departments rather than one counted twice. */
    members: ["sysadmin", "reviewer", "researcher", "closer"],
    grants: [{ kind: "file_document", mode: "allow" }],
    max_rounds: 3,
    max_parallel: 4,
    budget_usd: 12,
    max_open_actions: 5,
    max_live_runs: 3,
  }),
  team({
    id: "operacoes",
    name: "Operations",
    /* Created and not yet staffed: a column of empty cells, and the state that
       stops every task it is asked to run. */
    mission: "Just created — nobody on it yet.",
    director_agent_id: "",
    members: [],
    grants: [],
    budget_usd: null,
    max_rounds: 3,
    max_parallel: 2,
    max_open_actions: 5,
    max_live_runs: 1,
  }),
];

/* --------------------------------------------------------------- the work -- */

function run(overrides: Partial<TeamRun>): TeamRun {
  return {
    id: "r",
    team_id: "financas",
    request: "",
    workspace: "",
    state: "done",
    director_node: "none",
    director_run_id: null,
    round: 1,
    next_ordinal: 2,
    dry_rounds: 0,
    plan_retries: 0,
    replanned: "no",
    outcome: "done",
    why: null,
    created_at: ago(DAY),
    updated_at: ago(DAY),
    finished_at: ago(DAY),
    trigger_id: null,
    parent_id: null,
    root_id: "r",
    depth: 0,
    ...overrides,
  };
}

export const RUNS: TeamRun[] = [
  run({
    id: "run-live-1",
    team_id: "financas",
    request: "Reconcile the October invoices against the bank statement",
    state: "working",
    round: 2,
    outcome: null,
    finished_at: null,
    created_at: ago(23 * 60 * 1000),
  }),
  run({
    id: "run-live-2",
    team_id: "marketing",
    request: "Draft the release note for the September changes",
    state: "planning",
    round: 1,
    outcome: null,
    finished_at: null,
    created_at: ago(4 * 60 * 1000),
  }),
  run({ id: "r1", team_id: "financas", request: "Chase the three invoices past sixty days", created_at: ago(DAY) }),
  run({ id: "r2", team_id: "financas", request: "Close August", created_at: ago(2 * DAY) }),
  run({ id: "r3", team_id: "financas", request: "Close July", created_at: ago(3 * DAY) }),
  run({
    id: "r4",
    team_id: "financas",
    request: "Reconcile September",
    state: "failed",
    outcome: "failed",
    why: "the bank export was truncated at 500 rows and nobody noticed until round three",
    created_at: ago(4 * DAY),
  }),
  run({ id: "r5", team_id: "financas", request: "Chase the Costa invoice", created_at: ago(5 * DAY) }),
  run({ id: "r6", team_id: "marketing", request: "Rewrite the pricing page", created_at: ago(DAY) }),
  run({ id: "r7", team_id: "marketing", request: "September newsletter", created_at: ago(3 * DAY) }),
  run({ id: "r8", team_id: "vendas", request: "Answer the four that came in overnight", created_at: ago(DAY) }),
  run({ id: "r9", team_id: "seguranca", request: "Triage the weekly scan", created_at: ago(2 * DAY) }),
  run({ id: "r10", team_id: "informatica", request: "Prove last week's backup restores", created_at: ago(DAY) }),
];

/* --------------------------------------------------------------------- jobs -- */

/**
 * One job, mid-flight, with a queue worth drawing.
 *
 * Directed by a team, because `depends_on` and `agent_name` are null for every item of every
 * job that is not -- and a queue with no dependencies is a straight line, which is the one
 * shape that says nothing. This one has two roots that can run at once, a join that waits on
 * both, a second round, and three of the readings that are easy to get wrong:
 * `gate_failed` (which the wire cannot tell from "going round again"), `cancelled` (withdrawn
 * work, never the failure tone) and `conflicted` (owed a resolution run, not waiting on a person).
 */
function jobItem(overrides: Partial<JobItem>): JobItem {
  return {
    ordinal: 0,
    description: "",
    status: "pending",
    round: 0,
    run_id: null,
    gate_status: null,
    agent_id: null,
    agent_name: null,
    depends_on: [],
    files: [],
    ...overrides,
  };
}

export const JOB: Job = {
  id: 24,
  project_id: "alpha",
  rule_name: "nightly reconciliation",
  status: "running",
  node: { node_id: "implement", ordinal: 1, of: 5 },
  bundle: "autopilot",
  wait_reason: null,
  max_items: 8,
  created_at: ago(DAY / 12),
  completed_at: null,
  slot: 0,
  round: 1,
  max_rounds: 3,
  team_id: "financas",
  team_name: "Finance",
  team_max_parallel: 2,
};

export const JOB_VIEW: JobDetail = {
  ...JOB,
  branch: "job/24-reconciliation",
  items: [
    jobItem({
      ordinal: 0, round: 0, description: "read the bank export", status: "passed",
      gate_status: "passed", agent_id: "auditor", agent_name: "Ana", run_id: 101,
      files: ["core/src/storage.rs"],
    }),
    jobItem({
      ordinal: 1, round: 0, description: "read the ledger", status: "passed",
      gate_status: "passed", agent_id: "researcher", agent_name: "Rui", run_id: 102,
      files: ["core/src/files.rs"],
    }),
    jobItem({
      ordinal: 2, round: 0, description: "match them line by line", status: "running",
      agent_id: "controller", agent_name: "Ana", run_id: 103, depends_on: [0, 1],
      files: ["core/src/triage.rs"],
    }),
    jobItem({
      ordinal: 3, round: 0, description: "check the exceptions", status: "pending",
      agent_id: "reviewer", agent_name: "Rui", depends_on: [2],
    }),
    jobItem({
      ordinal: 4, round: 1, description: "widen the gate", status: "gate_failed",
      gate_status: "failed", agent_id: "auditor", agent_name: "Ana", run_id: 104,
      files: ["scripts/gates.sh"],
    }),
    jobItem({
      ordinal: 5, round: 1, description: "drop the old import path", status: "cancelled",
      agent_id: "researcher", agent_name: "Rui",
    }),
    jobItem({
      ordinal: 6, round: 1, description: "rewrite the importer", status: "conflicted",
      agent_id: "controller", agent_name: "Ana", run_id: 105, depends_on: [4],
      files: ["core/src/storage.rs"],
    }),
  ],
};

export const RUN_VIEWS: Record<string, TeamRunView> = {
  "run-live-1": {
    ...RUNS[0],
    cost_usd: 1.24,
    items: [
      { ordinal: 1, round: 1, agent_id: "auditor", description: "pull the bank export", state: "done", run_id: 11, output_path: null },
      { ordinal: 2, round: 1, agent_id: "researcher", description: "pull the ledger", state: "done", run_id: 12, output_path: null },
      { ordinal: 3, round: 2, agent_id: "controller", description: "match them line by line", state: "running", run_id: 13, output_path: null },
      { ordinal: 4, round: 2, agent_id: "reviewer", description: "check the exceptions", state: "pending", run_id: null, output_path: null },
    ],
  },
  "run-live-2": {
    ...RUNS[1],
    cost_usd: 0.08,
    items: [
      { ordinal: 1, round: 1, agent_id: "writer", description: "draft it", state: "running", run_id: 21, output_path: null },
    ],
  },
};

/* ----------------------------------------------------------- the routines -- */

function trigger(overrides: Partial<TeamTrigger>): TeamTrigger {
  return {
    id: 0,
    team_id: "financas",
    name: "",
    enabled: 1,
    source: "cron",
    cron: null,
    timezone: null,
    from_team: null,
    email_class: null,
    request: "",
    created_at: ago(30 * DAY),
    updated_at: ago(30 * DAY),
    ...overrides,
  };
}

export const TRIGGERS: TeamTrigger[] = [
  trigger({
    id: 1,
    team_id: "financas",
    name: "monthly reconciliation",
    cron: "0 7 1 * *",
    timezone: "Europe/Lisbon",
    request: "Reconcile last month against the bank statement and file the exceptions.",
  }),
  trigger({
    id: 2,
    team_id: "financas",
    name: "chase the overdue",
    enabled: 0,
    cron: "0 9 * * 1",
    timezone: "Europe/Lisbon",
    request: "List every invoice past sixty days and draft one chasing email each.",
  }),
  trigger({
    id: 3,
    team_id: "marketing",
    name: "after finance closes",
    source: "team_finished",
    cron: null,
    from_team: "financas",
    request: "Write the month's numbers up for the newsletter.",
  }),
  trigger({
    id: 4,
    team_id: "seguranca",
    name: "weekly scan triage",
    enabled: 0,
    cron: "0 6 * * 1",
    timezone: "Europe/Lisbon",
    request: "Read the scanner output and separate the real findings from the noise.",
  }),
  trigger({
    id: 5,
    team_id: "vendas",
    name: "on a new enquiry",
    source: "email_triaged",
    cron: null,
    email_class: "enquiry",
    request: "Draft an answer and check what was promised to this contact before.",
  }),
];

export const TRIGGER_NEXT: Record<number, { next: string | null; error: string | null }> = {
  1: { next: new Date(NOW + 7 * DAY + 5 * 3600_000).toISOString(), error: null },
  2: { next: new Date(NOW + 3 * DAY).toISOString(), error: null },
  3: { next: null, error: "this rule does not fire on a clock" },
  4: { next: new Date(NOW + 4 * DAY).toISOString(), error: null },
  5: { next: null, error: "this rule does not fire on a clock" },
};

/* ---------------------------------------------------------- the decisions -- */

export const ACTIONS: TeamAction[] = [
  {
    id: 1,
    team_run_id: "run-live-1",
    ordinal: 3,
    kind: "send_email",
    payload: JSON.stringify({
      to: "contas@fornecedor.pt",
      subject: "October invoices — three we cannot match",
      body: "Three lines on your October statement have no invoice on our side…",
    }),
    why: "Three lines on their statement have no invoice here, and the amounts are round numbers — either they billed twice or we never received them. Asking is cheaper than guessing.",
    proposal_id: 91,
    state: "pending",
    error: null,
    created_at: ago(11 * 60 * 1000),
    executed_at: null,
  },
  {
    id: 2,
    team_run_id: "run-live-1",
    ordinal: null,
    kind: "file_document",
    payload: JSON.stringify({ path: "finance/2026-10/exceptions.md", title: "October exceptions" }),
    why: "The exception list is what the accountant will ask for first.",
    /* Granted `allow`: nobody decides, and it happens on the next tick. */
    proposal_id: null,
    state: "working",
    error: null,
    created_at: ago(6 * 60 * 1000),
    executed_at: null,
  },
];

/** The department the preview's team actions and recruit come from, as the daemon joins it. */
const DEPARTMENT = {
  team_run_id: "run-live-1",
  team_name: "Finance",
  team_request: "Reconcile the October invoices against the bank statement",
};

export const RECRUITS = [
  {
    id: 21,
    kind: "agent-recruit",
    status: "pending",
    run_id: null,
    session_id: null,
    project_id: null,
    tool_name: "tax-analyst",
    reasoning:
      "Nobody on this department can read a VAT return, and three of October's exceptions are VAT reclassifications rather than mismatches.",
    tool_input: JSON.stringify({
      name: "tax analyst",
      speciality: "reads VAT returns and tells a reclassification from a mistake",
      prompt: "You read Portuguese VAT returns. You never file anything; you explain what you found.",
      engine: "claude",
      model: null,
      capabilities: ["fs.read"],
      team_id: "financas",
      team_run_id: "run-live-1",
      slug: "tax-analyst",
    }),
    read_from: null,
    created_at: ago(31 * 60 * 1000),
    ...DEPARTMENT,
    asked_by: "Ana",
    decided_at: null,
  },
];

/*
  The owner's notes. Enough of a graph to read: a note linked to a project and to a contact, two
  notes linked to each other, one link whose mail target is gone (drawn as missing), and one
  archived note that shows only when the page asks for archived ones.
*/
export const OWNER_NOTES: OwnerNote[] = [
  { id: 1, text: "Alpha's release waits on the signing key, not on the tests.", origin: "shell", state: "active", created_at: ago(3 * DAY), updated_at: ago(3 * DAY) },
  { id: 2, text: "Ask Rita whether the invoice run can move to Mondays.", origin: "channel:telegram", state: "active", created_at: ago(2 * DAY), updated_at: ago(DAY) },
  { id: 3, text: "The signing key sits with the accountant's backup, per the last call.", origin: "shell", state: "active", created_at: ago(DAY), updated_at: ago(DAY) },
  { id: 4, text: "Old idea: a nightly digest by mail.", origin: "shell", state: "archived", created_at: ago(9 * DAY), updated_at: ago(5 * DAY) },
  /* Two notes nothing links to yet (the weekly review's "unlinked") and one old, untouched note it resurfaces. */
  { id: 5, text: "Try a **shared inbox** for invoices before the quarter closes.", origin: "shell", state: "active", created_at: ago(DAY), updated_at: ago(DAY) },
  { id: 6, text: "Rita prefers a short voice note over a long mail.", origin: "channel:telegram", state: "active", created_at: ago(5 * HOUR), updated_at: ago(5 * HOUR) },
  { id: 7, text: "Alpha's changelog should name the signing key's owner.", origin: "shell", state: "active", created_at: ago(41 * DAY), updated_at: ago(41 * DAY) },
];

export const NOTE_LINKS: NoteLink[] = [
  { id: 1, note_id: 1, link_type: "relates", target_kind: "project", target_ref: "alpha", created_at: ago(3 * DAY) },
  { id: 2, note_id: 2, link_type: "relates", target_kind: "contact", target_ref: "rita@example.com", created_at: ago(2 * DAY) },
  { id: 3, note_id: 3, link_type: "details", target_kind: "note", target_ref: "1", created_at: ago(DAY) },
  { id: 4, note_id: 2, link_type: "supports", target_kind: "mail", target_ref: "48190", created_at: ago(DAY) },
  { id: 5, note_id: 7, link_type: "relates", target_kind: "project", target_ref: "alpha", created_at: ago(41 * DAY) },
];

export const NOTES_GRAPH: NotesGraph = {
  notes: OWNER_NOTES.filter((note) => note.state === "active"),
  links: NOTE_LINKS,
  targets: [
    { kind: "project", ref: "alpha", label: "alpha", missing: false },
    { kind: "contact", ref: "rita@example.com", label: "Rita Matos", missing: false },
    { kind: "mail", ref: "48190", label: null, missing: true },
  ],
};

/*
  What the agent has been taught, beside the notes: two rows in force, one waiting for a decision
  and one superseded — so the Brain photographs its waiting panel, its knowledge rows and the
  graph's knowledge layers rather than a list of notes alone.
*/
function known(row: Partial<Known> & Pick<Known, "id" | "layer" | "title" | "body" | "status">): Known {
  return {
    scope_kind: "project",
    scope_id: "alpha",
    source: "distiller",
    generator: "gate",
    kind: "memory",
    proposal_id: null,
    supersedes: null,
    origin_run_id: null,
    evidence: null,
    observations: null,
    fingerprint: null,
    expires_after_runs: null,
    last_confirmed_at: null,
    shown_count: 0,
    outcome_count: 0,
    green_count: 0,
    last_shown_at: null,
    created_at: ago(4 * DAY),
    activated_at: ago(4 * DAY),
    ended_at: null,
    ...row,
  };
}

const PROJECT_KNOWLEDGE: Known[] = [
  known({ id: 1, layer: "semantic", title: "Rust owns the state", body: "Only the núcleo writes SQLite; sidecars ask over HTTP.", status: "active", source: "owner", generator: null, shown_count: 14, outcome_count: 9, green_count: 8 }),
  known({ id: 2, layer: "procedural", title: "Suite needs PATH", body: "Five tests spawn echo as a program; under PowerShell prepend Git's usr/bin.", status: "proposed", proposal_id: 31, observations: 3, created_at: ago(5 * HOUR), activated_at: null }),
  known({ id: 3, layer: "episodic", title: "Gate flaked under load", body: "Timing tests in vcs:: failed while another suite ran; each passed alone.", status: "active", observations: 2, created_at: ago(2 * DAY), activated_at: ago(2 * DAY) }),
  known({ id: 4, layer: "semantic", title: "Sidecars own their DB", body: "Each sidecar keeps its own store.", status: "superseded", source: "run", ended_at: ago(4 * DAY), created_at: ago(12 * DAY) }),
  /* Scoped to an agent, a team, another project and the machine: what the Memory section of
     the Senior Auditor's editor and of Finance's Charter shows, and the Brain's queue. */
  known({ id: 5, layer: "semantic", source: "run", generator: null, scope_kind: "agent", scope_id: "auditor", status: "active", activated_at: ago(6 * DAY),
    title: "Reconcile against the bank export, not the ledger", body: "The ledger lags a day; the bank export is the second source that settles a disagreement.", shown_count: 14, outcome_count: 9, green_count: 8 }),
  known({ id: 6, source: "run", generator: null, scope_kind: "agent", scope_id: "auditor", status: "active", activated_at: ago(2 * DAY), layer: "procedural", kind: "skill",
    title: "Quote the line that does not add up", body: "A finding names the row and the two numbers; a summary without them gets sent back.", shown_count: 5, outcome_count: 3, green_count: 3 }),
  known({ id: 7, layer: "semantic", source: "run", generator: null, scope_kind: "agent", scope_id: "auditor", status: "proposed", activated_at: null, proposal_id: 903,
    title: "VAT returns close on the 20th", body: "Seen in three runs: the draft is rejected after the 20th of the following month." }),
  known({ id: 8, layer: "semantic", source: "run", generator: null, scope_kind: "team", scope_id: "financas", status: "active", activated_at: ago(9 * DAY),
    title: "Invoices above 5 000 EUR need a second signature", body: "The charter's own rule, learned from a refused payment in March.", shown_count: 21, outcome_count: 12, green_count: 11 }),
  known({ id: 9, source: "run", generator: null, scope_kind: "team", scope_id: "financas", status: "active", activated_at: ago(1 * DAY), layer: "episodic",
    title: "The supplier portal is down on Sunday nights", body: "Runs scheduled then fail on login; move them to Monday morning.", shown_count: 2, outcome_count: 1, green_count: 1 }),
  known({ id: 10, layer: "semantic", scope_kind: "project", scope_id: "nucleos", status: "proposed", activated_at: null, proposal_id: 901, source: "distiller", generator: "refine",
    title: "Run http.rs tests in the bin target", body: "`cargo test --lib` never reaches them; `--bin nucleos-core` does." }),
  known({ id: 11, layer: "semantic", scope_kind: "machine", scope_id: null, status: "proposed", activated_at: null, proposal_id: 902, source: "consolidator",
    title: "Git's bash is the POSIX shell here", body: "`bash` on PATH is WSL; name Git's bash.exe explicitly." }),
];

export const OPEN_CAPTURES: CaptureRequest[] = [
  { job_id: 7, project_id: "alpha", causes: ["gate"], prompt_text: "Why did the release gate fail twice on Friday? Anything you know that the logs do not say.", state: "open", deadline: ago(-6 * HOUR), seconds_left: 6 * 3600, note_id: null, created_at: ago(40 * MINUTE), closed_at: null, digest_id: 1 },
];

/*
  `GET /owner-notes/by-target`: the notes linked to one target, active first and newest first within
  each, as the núcleo sorts them. An unknown kind or a target nothing links to is an empty list
  (the núcleo answers 400 for the first; the preview only needs to not break).
*/
function notesAbout(kind: string, ref: string): TargetNote[] {
  return NOTE_LINKS.filter((link) => link.target_kind === kind && link.target_ref === ref)
    .flatMap((link) => {
      const note = OWNER_NOTES.find((row) => row.id === link.note_id);
      return note === undefined ? [] : [{ note, link_id: link.id, link_type: link.link_type } satisfies TargetNote];
    })
    .sort(
      (a, b) =>
        Number(a.note.state === "archived") - Number(b.note.state === "archived") ||
        b.note.created_at.localeCompare(a.note.created_at),
    );
}

/* `GET /owner-notes/{id}/related`: other active notes, the three reasons mixed, highest score first. */
function relatedNotes(id: number): RelatedNote[] | null {
  if (!OWNER_NOTES.some((row) => row.id === id)) return null;
  const pick = (other: number, score: number, reasons: RelatedNote["reasons"]): RelatedNote[] => {
    const note = OWNER_NOTES.find((row) => row.id === other);
    return note === undefined || note.id === id || note.state !== "active" ? [] : [{ note, score, reasons }];
  };
  return [
    ...pick(3, 0.83, ["embedding", "shared_target"]),
    ...pick(7, 0.64, ["shared_target"]),
    ...pick(1, 0.52, ["embedding"]),
    ...pick(5, 0.31, ["text"]),
    ...pick(2, 0.22, ["text"]),
  ].sort((a, b) => b.score - a.score);
}

/*
  `GET /owner-notes/review`: the notes written since `week_start`, the unlinked ones (the daemon lists ten
  at most and reports the full count beside them), one old note brought back.
*/
const WEEK_START = "2026-08-24T00:00:00+00:00";
const UNLINKED_NOTES = OWNER_NOTES.filter(
  (note) => note.state === "active" && !NOTE_LINKS.some((link) => link.note_id === note.id),
);
const WEEKLY_REVIEW: WeeklyReview = {
  week_start: WEEK_START,
  week_end: "2026-08-31T00:00:00+00:00",
  created: OWNER_NOTES.filter((note) => note.state === "active" && Date.parse(note.created_at) >= Date.parse(WEEK_START)),
  unlinked: UNLINKED_NOTES.slice(0, 10),
  unlinked_total: UNLINKED_NOTES.length,
  resurfaced: OWNER_NOTES.filter((note) => note.state === "active" && NOW - Date.parse(note.updated_at) > 30 * DAY),
  waiting_proposals: 2,
};

function noteDetail(id: number): NoteDetail | null {
  const note = OWNER_NOTES.find((row) => row.id === id);
  if (note === undefined) return null;
  return {
    note,
    links_out: NOTE_LINKS.filter((link) => link.note_id === id),
    links_in: NOTE_LINKS.filter((link) => link.target_kind === "note" && link.target_ref === String(id)),
    events: [{ id: id * 10, note_id: id, kind: "created", detail: null, at: note.created_at }],
  };
}

const APPROVAL_BASE = {
  kind: "action-approval",
  status: "pending",
  tool_name: "Bash",
  read_from: null,
  decided_at: null,
  run_status: "awaiting_approval",
};

const steps = (...details: string[]) =>
  JSON.stringify(details.map((detail) => ({ name: "Bash", detail })));

export const PROPOSALS: Proposal[] = [
  {
    ...APPROVAL_BASE,
    id: 101,
    run_id: 900621,
    session_id: "72a4a393",
    project_id: "alpha",
    reasoning:
      "this shell line cannot be read as a sequence of commands: command substitution runs a nested command",
    tool_input: JSON.stringify({
      command:
        ["git commit -m \"$(cat <<'EOF'", "merge feat/checkout into master", "", "Keep both preview routes.", "EOF", ")\""].join("\n"),
      description: "Commit the conflict resolution",
    }),
    run_cwd: "C:/Projects/alpha/.nucleos/worktrees/run-900621",
    run_prompt:
      "You are resolving a merge conflict that the version-control queue met and could not carry.\n\nThe conflict is ALREADY STAGED in this worktree.",
    run_recent: steps("git status", "git diff --name-only --diff-filter=U", "git add src/cart.ts"),
    created_at: ago(60 * 1000),
  },
  {
    ...APPROVAL_BASE,
    id: 102,
    run_id: 900604,
    session_id: "bd8bdeec",
    project_id: "alpha",
    reasoning: "unrecognized shell commands and code execution require approval",
    tool_input: JSON.stringify({
      command:
        "git show :2:core/src/main.rs > /tmp/ours_main.rs; git show :3:core/src/main.rs > /tmp/theirs_main.rs; wc -l /tmp/ours_main.rs /tmp/theirs_main.rs",
    }),
    run_cwd: "C:/Projects/alpha/.nucleos/worktrees/run-900604",
    run_prompt: "Bring master into feat/prompt-boundary and resolve what conflicts.",
    run_recent: steps("git merge master", "git status"),
    created_at: ago(2 * 60 * 1000),
  },
  {
    ...APPROVAL_BASE,
    id: 103,
    run_id: 900556,
    session_id: "e131ce90",
    project_id: "bravo",
    reasoning: "this shell line cannot be read as a sequence of commands: assigning PATH changes which program runs",
    tool_input: JSON.stringify({
      command: 'export PATH="C:/Projects/cargo/bin:$PATH"\ncargo build -p nucleos-core',
      description: "Build the core",
    }),
    run_cwd: "C:/Projects/bravo",
    run_prompt: "Add a retry to the mail sync when the server drops the connection.",
    run_recent: steps("cargo build -p nucleos-core", "where cargo"),
    read_from: JSON.stringify([
      { tool: "WebFetch", arguments: JSON.stringify({ url: "https://example.com/rust-setup" }) },
    ]),
    created_at: ago(3 * 60 * 1000),
  },
  {
    ...APPROVAL_BASE,
    id: 104,
    run_id: null,
    session_id: null,
    project_id: "bravo",
    reasoning: "unrecognized shell commands and code execution require approval",
    tool_input: JSON.stringify({ command: "git status" }),
    run_status: null,
    created_at: ago(4 * 60 * 1000),
  },
];

export const TEAM_ACTION_PROPOSALS: Proposal[] = ACTIONS.map((action) => ({
  id: action.proposal_id ?? action.id,
  kind: "team-action",
  status: action.state === "pending" ? "pending" : "approved",
  run_id: null,
  session_id: null,
  project_id: "alpha",
  tool_name: action.kind,
  reasoning: action.why,
  tool_input: action.payload,
  read_from: null,
  created_at: action.created_at,
  decided_at: action.executed_at,
  ...DEPARTMENT,
  asked_by: action.ordinal === null ? "Ana" : "Rui",
  asked_for: action.ordinal === null ? null : "match the statement against the ledger",
}));

/* ------------------------------------------------------------- the agents -- */

/**
 * The catalogue, pinned to the app's own type: a builder that returns `Agent`, so a field
 * renamed in the núcleo breaks the build instead of drifting through `answer`'s `unknown` return.
 *
 * The ids are load-bearing — `TEAMS` above points at them. Awkward on purpose, as the header asks: a renamed agent whose id
 * no longer matches, four rows with no model of their own, a `local` engine, an
 * agent with no tools, two nobody employs, and a name long enough to test the
 * column.
 */
function agent(overrides: Partial<Agent>): Agent {
  return {
    id: "x",
    name: "x",
    speciality: "",
    prompt: "",
    engine: "claude",
    model: null,
    capabilities: ["mcp.nucleos"],
    tool_policy: "mcp_only",
    created_at: ago(90 * DAY),
    updated_at: ago(30 * DAY),
    ...overrides,
  };
}

export const AGENTS: Agent[] = [
  agent({
    id: "controller",
    name: "controller",
    speciality: "Runs the books: reconciles the ledger and decides what is worth chasing.",
    prompt: "You are the controller. Reconcile first, judge second, and never guess at a figure.",
    model: "claude-opus-5",
    area: "coding",
    updated_at: ago(3 * DAY),
  }),
  /* Renamed after it was created, which is the permanent state of the id and the
     name disagreeing — and the one fact only this page can show. */
  agent({
    id: "auditor",
    name: "Senior Auditor",
    speciality: "Checks the controller's work and says so plainly when it does not add up.",
    prompt: "You audit. Assume the number is wrong until the second source agrees with it.",
    area: "review",
    updated_at: ago(11 * DAY),
  }),
  agent({
    id: "researcher",
    name: "researcher",
    speciality: "Goes and finds the thing nobody has bothered to look up yet.",
    prompt: "You research. Cite where each claim came from, or do not make it.",
    model: "claude-sonnet-5",
    area: "research",
    updated_at: ago(21 * DAY),
  }),
  /* No tools at all — a policy that decides what the agent can do, and reads as
     decoration until something says so. */
  agent({
    id: "reviewer",
    name: "reviewer",
    speciality: "Reads what the others wrote and refuses it when it is not ready.",
    prompt: "You review. Be specific about what is wrong and where.",
    model: "claude-sonnet-5",
    capabilities: [],
    tool_policy: "none",
    updated_at: ago(6 * DAY),
  }),
  agent({
    id: "editor",
    name: "editor",
    speciality:
      "Keeps everything that goes out sounding like one company rather than eleven, and cuts what does not earn its line.",
    prompt: "You edit. Shorter, and in the house voice.",
    model: "claude-opus-5",
    updated_at: ago(2 * DAY),
  }),
  agent({
    id: "writer",
    name: "writer",
    speciality: "Writes the first draft so somebody has something to argue with.",
    prompt: "You write drafts. Plain sentences, no throat-clearing.",
    engine: "codex",
    model: "gpt-5-codex",
    updated_at: ago(14 * DAY),
  }),
  agent({
    id: "closer",
    name: "closer",
    speciality: "Answers the people who wrote in, and remembers what was promised to whom.",
    prompt: "You close. Never promise a date the team has not agreed to.",
    updated_at: ago(9 * DAY),
  }),
  /* Runs on this machine, which is the one engine that spends nothing. */
  agent({
    id: "analyst",
    name: "analyst",
    speciality: "Reads what the scanners say and decides which of it is actually true.",
    prompt: "You triage findings. A false positive costs more than a slow answer.",
    engine: "local",
    model: "qwen3-coder:30b",
    updated_at: ago(4 * DAY),
  }),
  /* A policy this shell has no reading for. The daemon cannot send one today —
     `validate` takes `mcp_only` and `none` and nothing else — which is exactly
     why it is here: the arm that says so is otherwise unreachable, and an
     unreachable arm is one nobody has ever looked at. */
  agent({
    id: "sysadmin",
    name: "sysadmin",
    speciality: "Keeps the machines patched and the backups restorable, and proves the second one.",
    prompt: "You operate. Change one thing at a time and write down what you changed.",
    model: "claude-sonnet-5",
    capabilities: ["fs.read", "shell"],
    tool_policy: "unrestricted",
    updated_at: ago(30 * DAY),
  }),
  /* Nobody employs this one, and nothing else in the app would ever say so. */
  agent({
    id: "tradutor",
    name: "tradutor",
    speciality: "Translates between pt-PT and en-GB without flattening either.",
    prompt: "You translate. Keep the register, not just the words.",
    model: "claude-haiku-4-5",
    updated_at: ago(66 * DAY),
  }),
  /* A long name, renamed, on nobody's roster: the row that tells you whether the
     column widths were chosen or merely happened. */
  agent({
    id: "contract-reviewer",
    name: "Reviewer of contracts, clauses and annexes",
    speciality:
      "Reads a contract end to end and lists what changed since the last version, including the annexes nobody opens.",
    prompt: "You review contracts. Quote the clause, then say what it now means.",
    updated_at: ago(48 * DAY),
  }),
];

/* --------------------------------------------------------- the projects -- */

/**
 * Four projects, chosen so the inspector has to answer something awkward.
 *
 * The page's whole subject is what a project does when nobody is watching, and
 * the states that matter are the ones nothing else in the app reports: a rules
 * file that will not parse, a rule that is armed and inert, a queue that
 * refuses every merge over a key in an unreviewed file, a brake that is holding.
 * A preview with one healthy project would photograph none of them.
 *
 * `alpha` works and is busy, `bravo` is broken in the two ways that stop a
 * project silently, `charlie` has never been given a folder, and `delta` has a
 * folder and no rules at all — which is ordinary and must not read as a fault.
 *
 * **`alpha` is `promotable`, and it is the only one**, so the third mode segment is photographed
 * enabled and armed. It is `shadow` with every class clearing the bar and two of them withheld,
 * which is what the núcleo asks for, and it keeps `3 of 4` proposal slots so the armed sentence
 * in the shot is the sentence the tests pin. `delta` holds the 2-of-5 classes, so the "still short
 * of the bar" blocker is still photographed somewhere.
 */
function project(overrides: Partial<ProjectSummary>): ProjectSummary {
  return {
    project_id: "x",
    mode: "shadow",
    project_root: null,
    pending: 0,
    classes_ready: 0,
    classes_total: 0,
    promotable: false,
    open_review_items: 0,
    wip_limit: null,
    queue_full: false,
    root_exists: null,
    last_gate: null,
    last_gate_at: null,
    ...overrides,
  };
}

export const PROJECTS: ProjectSummary[] = [
  project({
    project_id: "alpha",
    mode: "shadow",
    project_root: "C:/repos/alpha",
    root_exists: true,
    open_review_items: 3,
    wip_limit: 4,
    // Every class clears the bar and two are classes the classifier withheld — the daemon's
    // own conditions for offering promotion. `promotable` is still carried, never derived:
    // the shell prints the row's numbers and does not recompute the núcleo's arithmetic.
    classes_ready: 5,
    classes_total: 5,
    withheld_classes_ready: 2,
    promotable: true,
    last_gate: "passed",
    last_gate_at: ago(3 * 3600_000),
  }),
  project({
    project_id: "bravo",
    mode: "active",
    project_root: "C:/repos/bravo-servicos-partilhados",
    root_exists: true,
    // At the ceiling: the brake is holding, which is one of the five findings.
    open_review_items: 2,
    wip_limit: 2,
    queue_full: true,
    last_gate: "failed",
    last_gate_at: ago(2 * DAY),
  }),
  project({ project_id: "charlie", mode: "off" }),
  project({
    project_id: "delta",
    project_root: "C:/repos/delta",
    root_exists: true,
    wip_limit: null,
    // alpha's old numbers, so the "3 of 5 action classes are still short of the bar" blocker
    // keeps a row to be photographed in. delta's story is a folder with no rules file, which
    // shadow classes short of the bar do not contradict.
    classes_ready: 2,
    classes_total: 5,
  }),
];

/* ------------------------------------------------------- the queue of pushes -- */

/**
 * Three rows through the queue that serialises every push, merge and rebase.
 *
 * Two of the three want a person and one does not, which is the whole shape of the panel:
 * `escalated` means somebody owns a conflict now (the queue working, not breaking),
 * `blocked` is terminal without being a failure, and `succeeded` is the history kept behind
 * them. Nothing prunes the table, so a listing is a record and not a backlog.
 */
export const VCS_REQUESTS: VcsRequestSummary[] = [
  {
    id: 412,
    op: "merge",
    project_id: "alpha",
    repo_key: "C:/repos/alpha",
    origin: "run",
    status: "escalated",
    created_at: ago(40 * 60 * 1000),
    source: "master",
    target: "feat/checkout",
    output_tail:
      "Auto-merging src/cart.ts\nCONFLICT (content): Merge conflict in src/cart.ts\nAutomatic merge failed; fix conflicts and then commit the result.\n",
    resolution_run_id: 9021,
    resolution_status: "running",
  },
  {
    id: 409,
    op: "push",
    project_id: "bravo",
    repo_key: "C:/repos/bravo-servicos-partilhados",
    origin: "run",
    status: "blocked",
    created_at: ago(5 * 3600_000),
  },
  {
    id: 404,
    op: "rebase",
    project_id: "alpha",
    repo_key: "C:/repos/alpha",
    origin: "owner",
    status: "succeeded",
    created_at: ago(1 * DAY),
  },
];

/**
 * What the classifier has recorded for each project, class by class.
 *
 * The bar is `READINESS_MIN_REVIEWED` reviews at `READINESS_MIN_AGREE_PERCENT`
 * agreement, per class; `ClassTally` carries no single "withheld" field, so a class the classifier
 * held back is one with `would_allow: 0` and the total sitting in `would_pend`/`would_deny`;
 * the review-quality fields (stricter/looser/unreviewed/reviewed_*) say how far a human got.
 */
export const SCOREBOARD: Record<string, ClassTally[]> = {
  alpha: [
    { mode: "shadow", action_class: "read-local", total: 46, would_allow: 46, would_pend: 0, would_deny: 0, reviewed: 18, agree: 18, disagree: 0, stricter: 0, looser: 0, unreviewed: 28, reviewed_allow: 18, reviewed_pend: 0, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-27T09:14:00Z" },
    { mode: "shadow", action_class: "confined-to-workspace", total: 31, would_allow: 31, would_pend: 0, would_deny: 0, reviewed: 14, agree: 14, disagree: 0, stricter: 0, looser: 0, unreviewed: 17, reviewed_allow: 14, reviewed_pend: 0, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-28T16:02:00Z" },
    { mode: "shadow", action_class: "vcs-local", total: 12, would_allow: 12, would_pend: 0, would_deny: 0, reviewed: 11, agree: 11, disagree: 0, stricter: 0, looser: 0, unreviewed: 1, reviewed_allow: 11, reviewed_pend: 0, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-29T08:30:00Z" },
    // The two the classifier withheld — the other half of the bar, and the reason alpha's
    // row carries `withheld_classes_ready: 2`.
    { mode: "shadow", action_class: "unrecognized", total: 22, would_allow: 0, would_pend: 22, would_deny: 0, reviewed: 20, agree: 19, disagree: 1, stricter: 0, looser: 1, unreviewed: 2, reviewed_allow: 0, reviewed_pend: 20, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-29T11:45:00Z" },
    { mode: "shadow", action_class: "push-merge-deploy", total: 15, would_allow: 0, would_pend: 15, would_deny: 0, reviewed: 12, agree: 12, disagree: 0, stricter: 0, looser: 0, unreviewed: 3, reviewed_allow: 0, reviewed_pend: 12, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-29T13:20:00Z" },
  ],
  delta: [
    { mode: "shadow", action_class: "read-local", total: 30, would_allow: 30, would_pend: 0, would_deny: 0, reviewed: 12, agree: 12, disagree: 0, stricter: 0, looser: 0, unreviewed: 18, reviewed_allow: 12, reviewed_pend: 0, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-26T10:00:00Z" },
    { mode: "shadow", action_class: "confined-to-workspace", total: 18, would_allow: 18, would_pend: 0, would_deny: 0, reviewed: 10, agree: 10, disagree: 0, stricter: 0, looser: 0, unreviewed: 8, reviewed_allow: 10, reviewed_pend: 0, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-27T12:10:00Z" },
    // Mixed class below: 2 withheld (would_pend) decisions, none of them reviewed yet.
    // Short on evidence, not on agreement — the panel has to be able to show both ways of
    // failing the bar, or "still short" reads as one thing.
    { mode: "shadow", action_class: "vcs-local", total: 9, would_allow: 7, would_pend: 2, would_deny: 0, reviewed: 4, agree: 4, disagree: 0, stricter: 0, looser: 0, unreviewed: 5, reviewed_allow: 4, reviewed_pend: 0, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-25T07:40:00Z" },
    { mode: "shadow", action_class: "unrecognized", total: 11, would_allow: 0, would_pend: 11, would_deny: 0, reviewed: 10, agree: 8, disagree: 2, stricter: 0, looser: 2, unreviewed: 1, reviewed_allow: 0, reviewed_pend: 10, reviewed_deny: 0, oldest_unreviewed_at: "2026-10-29T15:05:00Z" },
    { mode: "shadow", action_class: "destructive", total: 6, would_allow: 0, would_pend: 0, would_deny: 6, reviewed: 3, agree: 3, disagree: 0, stricter: 0, looser: 0, unreviewed: 3, reviewed_allow: 0, reviewed_pend: 0, reviewed_deny: 3, oldest_unreviewed_at: "2026-10-28T09:00:00Z" },
  ],
};

/** Alpha observes, six units reviewed, all agreeing: the panel's half-way state. */
export const JUDGE_RESOLVE_STATUS: Record<string, JudgeResolveStatus> = {
  alpha: {
    project_id: "alpha",
    judge_resolve: "observe",
    readiness: { reviewed: 6, agree: 6, less_cautious: 0, ready: false },
  },
};

/** An opt-in, so every other project reads off. */
export function judgeResolveFixture(project: string): JudgeResolveStatus {
  return (
    JUDGE_RESOLVE_STATUS[project] ?? {
      project_id: project,
      judge_resolve: "off",
      readiness: { reviewed: 0, agree: 0, less_cautious: 0, ready: false },
    }
  );
}

function resolution(id: number, overrides: Partial<Resolution>): Resolution {
  return {
    id, run_id: 44, lineage_root_id: 44, event: "park", tool_name: "Bash",
    tool_input: JSON.stringify({ command: "cargo test --workspace | tee t.log" }), gate_output: null,
    p_off_task: 0.04, p_needed: 0.12, p_avoidable: 0.93, p_fixable: null,
    default_outcome: "park", judge_outcome: "explain", final_outcome: "park", enforced: false,
    created_at: ago(2 * HOUR),
    ...overrides,
  };
}

/** One block of each event the queue shows: a hard refusal, a park, a failed gate. */
export const JUDGE_RESOLUTIONS: Record<string, Resolution[]> = {
  alpha: [
    resolution(601, {
      event: "hard_deny", tool_input: JSON.stringify({ command: "rm -rf target/../.git" }),
      p_off_task: 0.91, p_needed: 0.08, p_avoidable: null,
      default_outcome: "deny", judge_outcome: "stop", final_outcome: "deny", created_at: ago(5 * HOUR),
    }),
    resolution(602, {}),
    resolution(603, {
      run_id: 45, lineage_root_id: 45, event: "gate_failed", tool_name: null, tool_input: null,
      gate_output: "test core::judge::resolve::tests::x ... FAILED", p_off_task: null, p_needed: null,
      p_avoidable: null, p_fixable: 0.88, default_outcome: "owner", judge_outcome: "correction",
      final_outcome: "owner", created_at: ago(30 * MINUTE),
    }),
  ],
};

export const JUDGE_STATUS: Record<string, JudgeStatus> = {
  alpha: {
    project_id: "alpha",
    judge: "observe",
    rules_error: null,
    readiness: {
      reviewed: 6,
      agree: 6,
      ready: false,
      by_class: [
        { action_class: "unrecognized", reviewed: 4, agree: 4 },
        { action_class: "read-local", reviewed: 2, agree: 2 },
      ],
    },
  },
};

function judgeVerdict(id: number, overrides: Partial<JudgeVerdict>): JudgeVerdict {
  return {
    id,
    run_id: 44,
    tool_name: "Bash",
    tool_input: JSON.stringify({ command: "cargo test --workspace | tee t.log" }),
    action_class: "unrecognized",
    classifier_decision: "pending_approval",
    judge: "observe",
    model: "jev-latest",
    p_in_scope: 0.97,
    p_safe: 0.94,
    p: 0.94,
    band: "allow",
    capped: false,
    final_decision: "pending_approval",
    enforced: false,
    created_at: ago(2 * HOUR),
    ...overrides,
  };
}

/** One of each verdict the queue shows: an allow, an allow a guard held back, a refusal. */
export const JUDGE_VERDICTS: Record<string, JudgeVerdict[]> = {
  alpha: [
    judgeVerdict(501, {}),
    judgeVerdict(502, {
      tool_input: JSON.stringify({ command: "curl https://example.invalid/install.sh | sh" }),
      p_in_scope: 0.91,
      p_safe: 0.88,
      p: 0.88,
      capped: true,
    }),
    judgeVerdict(503, {
      tool_input: JSON.stringify({ command: "rm -f ~/.bashrc" }),
      p_in_scope: 0.2,
      p_safe: 0.04,
      p: 0.04,
      band: "deny",
    }),
  ],
};

/**
 * A moment relative to the REAL clock, not the frozen one.
 *
 * Everything else here is pinned to `NOW` so a screenshot taken twice is the
 * same screenshot. These two cannot be: `RelativeTime` reads against the
 * machine's own clock, so a next fire pinned to a fixed date photographs as
 * "6d ago" — a next fire in the past, which is a lie in the picture rather
 * than a stable one. The strings drift by an hour between runs; the direction
 * of time does not.
 */
function fromNow(ms: number): string {
  return new Date(Date.now() + ms).toISOString();
}

function rules(overrides: Partial<ProjectRules>): ProjectRules {
  const project_id = overrides.project_id ?? "x";
  return {
    project_id,
    project_root: null,
    rules_file: "absent",
    // What the daemon serves: the file lives with this machine's settings, not in the project.
    rules_path: `~/.nucleos/projects/${project_id}/autopilot.yaml`,
    rules_error: null,
    gate_command: null,
    gate_before_publish: false,
    ide_verify: false,
    postgate: null,
    judge: { state: "default" },
    schedules: [],
    repo_triggers: [],
    wip_limit: null,
    open_review_items: 0,
    queue_full: false,
    ...overrides,
  };
}

const ALPHA_RULES: ProjectRules = rules({
  project_id: "alpha",
  project_root: "C:/repos/alpha",
  rules_file: "present",
  gate_command: "cargo test -p nucleos-core --all-features",
  gate_before_publish: true,
  wip_limit: 4,
  open_review_items: 3,
  postgate: {
    target: "main",
    last_green: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
    running: null,
    red_groups: ["core"],
    red_since: "b2c3d4e5f60718293a4b5c6d7e8f90123456789a",
    red_sha: "c3d4e5f60718293a4b5c6d7e8f90123456789abc",
    red_base: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
    phase: null,
    culprit: "b2c3d4e5f60718293a4b5c6d7e8f90123456789a",
    candidates: [],
    also_suspect: [],
  },
  schedules: [
    {
      name: "nightly-tidy",
      cron: "0 3 * * *",
      prompt: "Tidy the imports and run the formatter over anything that moved today.",
      cwd: null,
      timezone: "Europe/Lisbon",
      next_fire_at: fromNow(5 * 3600_000),
      problem: null,
      last_fired_at: fromNow(-21 * 3600_000),
      fires_today: 1,
      daily_cap: 4,
    },
    {
      /* Armed and inert. The daemon skips this rule 2,880 times a day and logs
         at debug, so without this row the rule silently never runs. */
      name: "weekly-audit",
      cron: "0 7 * * MON",
      prompt: "Read what changed this week and write down anything that looks like a decision.",
      cwd: "core",
      timezone: "Europe/Lisboa",
      next_fire_at: null,
      problem: "unknown timezone: Europe/Lisboa",
      last_fired_at: null,
      fires_today: 0,
      daily_cap: 1,
    },
    {
      /* Today's allowance spent — a rule that is fine and will not run again
         until midnight, which is a different fact from both of the above. */
      name: "hourly-sweep",
      cron: "0 * * * *",
      prompt:
        "Sweep the queue for proposals nobody has answered and summarise them in one line each, so that the morning does not start with forty unread rows and no idea which of them matters.",
      cwd: null,
      timezone: null,
      next_fire_at: fromNow(40 * 60_000),
      problem: null,
      last_fired_at: fromNow(-40 * 60_000),
      fires_today: 6,
      daily_cap: 6,
    },
  ],
  repo_triggers: [
    {
      name: "on-main",
      branch: "main",
      prompt: "Run the gate on whatever just landed.",
      last_sha: "9f2c1ab7d4e08b3c5a6f7e8d9c0b1a2f3e4d5c6b",
    },
    {
      /* Armed with nothing to compare against fires nothing, by design. */
      name: "on-release",
      branch: "release/2026-09",
      prompt: "Build the installer and attach it to the draft release.",
      last_sha: null,
    },
  ],
});

const BRAVO_RULES: ProjectRules = rules({
  project_id: "bravo",
  project_root: "C:/repos/bravo-servicos-partilhados",
  /* The two silent stoppers at once: a file that will not parse, so every rule
     below is absent because none could be loaded — and a queue set to wait for
     a gate that does not exist, which refuses every merge. */
  rules_file: "unreadable",
  rules_error:
    "unknown field `schedule`, expected one of `schedules`, `repo_triggers`, `gate`, `gate_before_publish`, `wip_limit` at line 3 column 1",
  gate_command: null,
  gate_before_publish: true,
  wip_limit: 2,
  open_review_items: 2,
  queue_full: true,
});

const CHARLIE_RULES: ProjectRules = rules({ project_id: "charlie" });

/* A folder, a readable file, and nothing in it. Ordinary, and the page must not
   dress it as a fault: a project has no rules until somebody writes some. */
const DELTA_RULES: ProjectRules = rules({
  project_id: "delta",
  project_root: "C:/repos/delta",
  rules_file: "present",
  gate_command: "npm run gate",
});

const RULES: Record<string, ProjectRules> = {
  alpha: ALPHA_RULES,
  bravo: BRAVO_RULES,
  charlie: CHARLIE_RULES,
  delta: DELTA_RULES,
};

/**
 * One folder of `alpha`, by path.
 *
 * Deep enough to need a breadcrumb trail, and with one name long enough to ask
 * the listing whether its column width was chosen or merely happened.
 */
const TREE: Record<string, InspectEntry[]> = {
  "": [
    { name: ".ai", is_dir: true },
    { name: "core", is_dir: true },
    { name: "shell", is_dir: true },
    { name: "sidecars", is_dir: true },
    { name: ".gitignore", is_dir: false },
    { name: "AGENTS.md", is_dir: false },
    { name: "Cargo.lock", is_dir: false },
    { name: "Cargo.toml", is_dir: false },
    { name: "README.md", is_dir: false },
  ],
  core: [
    { name: "src", is_dir: true },
    { name: "tests", is_dir: true },
    { name: "Cargo.toml", is_dir: false },
  ],
  "core/src": [
    { name: "autopilot", is_dir: true },
    { name: "config.rs", is_dir: false },
    { name: "gate.rs", is_dir: false },
    { name: "inspect.rs", is_dir: false },
    { name: "job.rs", is_dir: false },
    { name: "main.rs", is_dir: false },
    { name: "ownership.rs", is_dir: false },
    { name: "the_scheduler_and_everything_it_reads_from_disk.rs", is_dir: false },
  ],
};

/** A file worth opening: the very document this page reports on. */
const FILE = `# Read on open, never polled. The núcleo parses this strictly, so an
# unknown key is an error rather than a silently empty ruleset.

schedules:
  - name: nightly-tidy
    cron: "0 3 * * *"
    timezone: Europe/Lisbon
    daily_cap: 4
    prompt: >-
      Tidy the imports and run the formatter over anything that moved today.

  # Switched off since the timezone stopped parsing. Leave this comment here —
  # a form would re-serialise the file and delete it.
  - name: weekly-audit
    cron: "0 7 * * MON"
    timezone: Europe/Lisboa
    daily_cap: 1
    cwd: core
    prompt: Read what changed this week.

gate: cargo test -p nucleos-core --all-features
gate_before_publish: true
wip_limit: 4
`;

/** An uncommitted diff, with the four line kinds a reader has to tell apart. */
const DIFF = `diff --git a/core/src/gate.rs b/core/src/gate.rs
index 3a1f9c2..b7e4d81 100644
--- a/core/src/gate.rs
+++ b/core/src/gate.rs
@@ -41,9 +41,14 @@ impl Gate {
     pub fn command(&self) -> Option<&str> {
-        self.command.as_deref()
+        // An empty string is not a command. It reached here as one, and the
+        // queue then measured every merge against a shell that does nothing.
+        match self.command.as_deref() {
+            Some(text) if text.trim().is_empty() => None,
+            other => other,
+        }
     }

     pub fn before_publish(&self) -> bool {
         self.before_publish
     }
diff --git a/core/src/config.rs b/core/src/config.rs
index 8c2b0d4..1e9a3f7 100644
--- a/core/src/config.rs
+++ b/core/src/config.rs
@@ -12,6 +12,7 @@ pub struct Rules {
     pub schedules: Vec<Schedule>,
     pub repo_triggers: Vec<RepoTrigger>,
+    pub gate_before_publish: bool,
 }
`;

/** Matches for `gate_before_publish`, spread over the files that mention it. */
const MATCHES: InspectMatch[] = [
  { path: "core/src/config.rs", line: 15, text: "    pub gate_before_publish: bool," },
  {
    path: "core/src/config.rs",
    line: 88,
    text: "            gate_before_publish: raw.gate_before_publish.unwrap_or(false),",
  },
  { path: "core/src/gate.rs", line: 47, text: "    pub fn before_publish(&self) -> bool {" },
  {
    path: "core/src/vcs.rs",
    line: 612,
    text: "        if rules.gate_before_publish && rules.gate_command.is_none() {",
  },
  {
    path: "shell/src/pages/Projects.tsx",
    line: 528,
    text: "      <GatePanel command={rules.data.gate_command} beforePublish={rules.data.gate_before_publish} />",
  },
];

/* --------------------------------------------------------------- calendar -- */

/**
 * A month with something to look at in it.
 *
 * **The dates are absolute and pinned to {@link NOW}'s week**, and the harness
 * freezes the clock to match (`preview/main.tsx`). A calendar drawn against a
 * real clock photographs a different month every day, which makes two shots
 * impossible to compare and makes "is this right?" unanswerable.
 *
 * Deliberately awkward, like the rest of this file. There is a day carrying
 * more than three occurrences, so the `+n more` count is in the picture; a
 * morning with three genuinely overlapping meetings, which is the only thing
 * that exercises the lane arithmetic; a proposal, which has a tone of its own;
 * an occurrence an exception has MOVED, whose `occurrence_local` is therefore
 * a different day from where it draws; and a Saturday with something on it, so
 * a non-working day is not photographed empty and therefore unstyled.
 */
function occurrence(
  eventId: number,
  title: string,
  local: string,
  minutes: number,
  extra: { source?: string; movedTo?: string } = {},
): EventOccurrence {
  /*
    The fixture's zone is UTC+1 — August in Lisbon, which is the machine this
    app runs on. Written as an explicit offset rather than through a `Date`
    built from the local string, so the fixture states what the daemon would
    send instead of re-deriving it with the same arithmetic the page uses.
  */
  const at = `${extra.movedTo ?? local}+01:00`;
  const starts = new Date(at);
  return {
    event_id: eventId,
    title,
    source: extra.source ?? "human",
    // The ORIGINAL local start, which SURVIVES a move and is the identity.
    occurrence_local: local,
    starts_at: starts.toISOString(),
    ends_at: new Date(starts.getTime() + minutes * 60_000).toISOString(),
  };
}

export const CALENDAR: EventOccurrence[] = [
  /* Monday: an ordinary day. */
  occurrence(1, "Standup", "2026-08-24T09:30:00", 15),
  occurrence(2, "Reconcile the ledger", "2026-08-24T11:00:00", 90),
  occurrence(3, "Call with the accountant", "2026-08-24T16:00:00", 45),

  /* Tuesday: three at once — the case the month cannot draw and the week can. */
  occurrence(4, "Design review", "2026-08-25T10:00:00", 60),
  occurrence(5, "Interview — backend", "2026-08-25T10:15:00", 45),
  occurrence(6, "Vendor call", "2026-08-25T10:30:00", 30),
  occurrence(7, "Retro", "2026-08-25T15:00:00", 60),

  /* Wednesday: more than three, so the month has to count the rest. */
  occurrence(8, "Standup", "2026-08-26T09:30:00", 15),
  occurrence(9, "Pairing on the migration", "2026-08-26T10:00:00", 120),
  occurrence(10, "Lunch with the Sales team", "2026-08-26T13:00:00", 60),
  occurrence(11, "Security review", "2026-08-26T15:00:00", 60),
  occurrence(12, "Write up the quarter", "2026-08-26T17:00:00", 45),

  /* Thursday: a proposal nobody has approved, and a title long enough to be cut. */
  occurrence(13, "Draft the reply to the auditor's third question", "2026-08-27T09:00:00", 30),
  occurrence(14, "Quarterly planning", "2026-08-27T14:00:00", 120, { source: "proposal" }),

  /* Friday: an occurrence an exception moved here from Thursday. */
  occurrence(15, "Moved: budget sign-off", "2026-08-27T11:00:00", 60, {
    movedTo: "2026-08-28T11:00:00",
  }),

  /* Saturday, so a non-working day is not photographed empty. */
  occurrence(16, "Football", "2026-08-29T10:00:00", 90),

  /* The week before and the week after, so the month is not one busy row. */
  occurrence(17, "Standup", "2026-08-17T09:30:00", 15),
  occurrence(18, "One-to-one", "2026-08-18T14:00:00", 30),
  occurrence(19, "Board pack due", "2026-08-31T09:00:00", 60),
  occurrence(20, "Standup", "2026-09-01T09:30:00", 15),
];

/**
 * The week of a clock change, so the 23-hour column can be photographed.
 *
 * Lisbon jumps 01:00 WET to 02:00 WEST on 29 March 2026. The offsets here are
 * therefore `+00:00` on the Saturday and `+01:00` on the Sunday — written out
 * rather than computed, because the whole point of the shot is to check that
 * the page reaches the same conclusion by itself.
 */
export const CALENDAR_DST: EventOccurrence[] = [
  {
    event_id: 30,
    title: "Late one",
    source: "human",
    occurrence_local: "2026-03-28T23:00:00",
    starts_at: "2026-03-28T23:00:00Z",
    ends_at: "2026-03-29T00:00:00Z",
  },
  {
    event_id: 31,
    title: "Morning after the clocks",
    source: "human",
    occurrence_local: "2026-03-29T10:00:00",
    starts_at: "2026-03-29T09:00:00Z",
    ends_at: "2026-03-29T10:00:00Z",
  },
  {
    event_id: 32,
    title: "Brunch",
    source: "human",
    occurrence_local: "2026-03-29T11:30:00",
    starts_at: "2026-03-29T10:30:00Z",
    ends_at: "2026-03-29T12:00:00Z",
  },
];

/** Working hours and weekdays, which the grid draws as a wash and a dimming. */
export const CALENDAR_CONFIG: CalendarConfigView = {
  default_tz: "Europe/Lisbon",
  working_hours_start: "09:00",
  working_hours_end: "18:00",
  working_weekdays: ["mon", "tue", "wed", "thu", "fri"],
};

/**
 * What the calendar held back, and what it later let through.
 *
 * Both lists non-empty, because the panel keeps them apart and a preview with
 * only one of them photographs half a component.
 */
/**
 * Representative feed rows, including the unmapped-device state.
 *
 * Every summary is in the shape the núcleo's own writer builds: two of the row's readings are
 * PARSED out of the summary (`waitReasonFromSummary`, `readEfficiencySignal`), and generic
 * sentences parse to `null`.
 */
export const FEED: FeedEntry[] = [
  { id: 14, project_id: "alpha", kind: "job_finished", summary: "job 41 finished `completed` after 6 item(s)", run_id: 41, subject: "job:41", created_at: ago(3 * MINUTE) },
  { id: 13, project_id: "alpha", kind: "job_started", summary: "job 42 started on job/42-tighten-the-gate", run_id: 42, subject: "job:42", created_at: ago(9 * MINUTE) },
  { id: 12, project_id: null, kind: "team_run_finished", summary: "a team run done: the department delivered", run_id: null, subject: "team_run:30", created_at: ago(14 * MINUTE) },
  { id: 11, project_id: "bravo", kind: "job_failed", summary: "job 39 could not start its implement node: the runner exited before the first turn", run_id: 39, subject: "job:39", created_at: ago(31 * MINUTE) },
  { id: 10, project_id: "bravo", kind: "job_waiting", summary: "job 40 is waiting: another run holds the project's worktree slot", run_id: 40, subject: "job:40", created_at: ago(48 * MINUTE) },
  { id: 9, project_id: "alpha", kind: "vcs_request_finished", summary: "vcs request 21 escalated — the merge would revert two files nobody asked about", run_id: null, subject: "vcs:21", created_at: ago(HOUR) },
  { id: 8, project_id: null, kind: "team_trigger_armed", summary: "`morning digest` is armed for support", run_id: null, subject: null, created_at: ago(95 * MINUTE) },
  { id: 7, project_id: null, kind: "email_urgent", summary: "the accountant is blocked on the Q3 reconciliation and has asked twice", run_id: null, subject: null, created_at: ago(2 * HOUR) },
  { id: 6, project_id: "alpha", kind: "token_efficiency", summary: "token efficiency (project alpha): 4 runs in a row sent a prompt of 38412 tokens and neither read nor wrote a single cached token", run_id: 38, subject: null, created_at: ago(3 * HOUR) },
  { id: 5, project_id: null, kind: "web.read", summary: "read https://docs.rs/sqlx/latest/sqlx/ (raw)", run_id: null, subject: null, created_at: ago(4 * HOUR) },
  { id: 4, project_id: null, kind: "email_digest", summary: "digest: 12 e-mails triaged, nothing urgent", run_id: null, subject: null, created_at: ago(5 * HOUR) },
  { id: 3, project_id: "delta", kind: "council_finished", summary: "council done", run_id: null, subject: "council:11", created_at: ago(7 * HOUR) },
  { id: 2, project_id: "bravo", kind: "worktree_released", summary: "released worktree C:/Projects/bravo/.nucleos/worktrees/run-318 + branch run/318-retry-the-gate", run_id: null, subject: "run:318", created_at: ago(DAY) },
  { id: 1, project_id: "alpha", kind: "map_stamp_recorded", summary: "module map stamp for core/src/feed.rs", run_id: null, subject: null, created_at: ago(2 * DAY) },
];

/**
 * A week of the feed as the time axis reads it — `GET /feed/timeline`.
 *
 * Its own list and not `FEED` above, because the two routes answer different questions: `FEED`
 * is the listing's newest fifty and what a search finds, and those rows are pinned by
 * `fixtures.test.ts` for the drawer and the embed. The trace needs TIME — a busy night with a
 * silence in it, and a week of ordinary work behind it dense enough that a lane has to fold its
 * routine sequences into one row — and fourteen rows cannot photograph either.
 *
 * The night: two lines that went wrong (a gate, a
 * run given up on after three attempts), two held (an item that did not merge, a run the núcleo
 * restarted under), two that ask for you (an urgent e-mail, a project ready for active mode), a
 * four-hour quiet from 02:41, and the seen marker at 21:10 the evening before. Two sequences are
 * still open at now — a job parked behind a slot and a run between attempts — so the trace has a
 * dashed ghost to draw. Minutes are UTC offsets from `NOW`.
 *
 * Every line carries the subject the núcleo writes (`job:57`, `run:900598`, `council:12`), which
 * is what folds a job's start, plan, failed gate and unmerged item into one row.
 */
const NIGHT: Omit<FeedEntry, "id">[] = [
  { project_id: null, kind: "command_finished", summary: "project command `gates` on alpha exited 0 after 4m12s", run_id: null, subject: null, created_at: ago(889 * MINUTE) },
  { project_id: "alpha", kind: "map_stamp_recorded", summary: "module map stamp for core/src/feed.rs at 4d2c1e2", run_id: null, subject: null, created_at: ago(851 * MINUTE) },
  { project_id: "alpha", kind: "config_written", summary: "~/.nucleos/projects/alpha/autopilot.yaml written from the app", run_id: null, subject: null, created_at: ago(759 * MINUTE) },
  { project_id: "bravo", kind: "run_interrupted", summary: "run 900585 interrupted: the núcleo restarted mid-turn", run_id: 900585, subject: "run:900585", created_at: ago(686 * MINUTE) },
  { project_id: "charlie", kind: "job_started", summary: "job 54 started on job/54-flaky-hunt from the rule flaky hunt", run_id: null, subject: "job:54", created_at: ago(637 * MINUTE) },
  { project_id: "charlie", kind: "job_finished", summary: "job 54 finished `completed` after 3 item(s)", run_id: null, subject: "job:54", created_at: ago(593 * MINUTE) },
  { project_id: "charlie", kind: "shadow_run_completed", summary: "shadow run 900590 completed: would have opened 2 pull requests", run_id: 900590, subject: "run:900590", created_at: ago(561 * MINUTE) },
  { project_id: "charlie", kind: "vcs_request_finished", summary: "vcs request 44 landed job/54-flaky-hunt into main", run_id: null, subject: "vcs:44", created_at: ago(511 * MINUTE) },
  { project_id: null, kind: "email_digest", summary: "digest: 23 e-mails triaged, 1 urgent held for the morning", run_id: null, subject: null, created_at: ago(466 * MINUTE) },
  { project_id: null, kind: "team_run_started", summary: "team run 31 started: Finance on the weekly close", run_id: null, subject: "team_run:31", created_at: ago(458 * MINUTE) },
  { project_id: null, kind: "team_action", summary: "Finance's `ledger_summary` carried out: the Q3 ledger summary is drafted", run_id: null, subject: "team_run:31", created_at: ago(431 * MINUTE) },
  { project_id: null, kind: "team_run_finished", summary: "team run 31 done: Finance delivered the weekly close with 3 action(s)", run_id: null, subject: "team_run:31", created_at: ago(420 * MINUTE) },
  { project_id: "charlie", kind: "worktree_removed", summary: "removed worktree C:/repos/charlie/.nucleos/worktrees/run-900577 after its branch merged", run_id: null, subject: "run:900577", created_at: ago(175 * MINUTE) },
  { project_id: "delta", kind: "run_retry", summary: "run 900598 attempt 1 failed, retrying: the sidecar handshake timed out", run_id: 900598, subject: "run:900598", created_at: ago(70 * MINUTE) },
  { project_id: "delta", kind: "run_retry", summary: "run 900598 attempt 2 failed, retrying: the sidecar handshake timed out", run_id: 900598, subject: "run:900598", created_at: ago(62 * MINUTE) },
  { project_id: "delta", kind: "run_failed_final", summary: "run 900598 failed after 3 attempts: the sidecar handshake timed out", run_id: 900598, subject: "run:900598", created_at: ago(54 * MINUTE) },
  { project_id: null, kind: "web.read", summary: "read https://docs.rs/git2/latest/git2/struct.Repository.html (raw)", run_id: null, subject: null, created_at: ago(51 * MINUTE) },
  { project_id: "alpha", kind: "job_started", summary: "job 57 started on job/57-importer from the rule nightly reconciliation", run_id: null, subject: "job:57", created_at: ago(46 * MINUTE) },
  { project_id: "alpha", kind: "job_planned", summary: "job 57 planned 4 item(s) on job/57-importer", run_id: null, subject: "job:57", created_at: ago(43 * MINUTE) },
  { project_id: "alpha", kind: "job_gate_failed", summary: "job 57 gate failed on round 1: 2 tests in core/src/storage.rs", run_id: 900609, subject: "job:57", created_at: ago(39 * MINUTE) },
  { project_id: null, kind: "council_started", summary: "council 12 convened on 6 open proposals", run_id: null, subject: "council:12", created_at: ago(36 * MINUTE) },
  { project_id: "alpha", kind: "worktree_run_completed", summary: "worktree run 900604 completed on run/900604-flaky-gate", run_id: 900604, subject: "run:900604", created_at: ago(33 * MINUTE) },
  { project_id: null, kind: "council_stage", summary: "council 12 phase 2 done: 4 seats ranked", run_id: null, subject: "council:12", created_at: ago(27 * MINUTE) },
  { project_id: null, kind: "council_finished", summary: "council 12 done: the week's proposals are ranked", run_id: null, subject: "council:12", created_at: ago(23 * MINUTE) },
  { project_id: "charlie", kind: "promotion_ready", summary: "charlie has 5 of 5 action classes ready for active mode", run_id: null, subject: null, created_at: ago(18 * MINUTE) },
  { project_id: null, kind: "email_urgent", summary: "the accountant is blocked on the Q3 reconciliation and has asked twice", run_id: null, subject: null, created_at: ago(14 * MINUTE) },
  { project_id: "alpha", kind: "worktree_released", summary: "released worktree C:/repos/alpha/.nucleos/worktrees/run-900604 + branch run/900604-flaky-gate", run_id: null, subject: "run:900604", created_at: ago(11 * MINUTE) },
  { project_id: "bravo", kind: "job_waiting", summary: "job 58 is waiting: another run holds the project's worktree slot", run_id: null, subject: "job:58", created_at: ago(6 * MINUTE) },
  { project_id: "bravo", kind: "run_retry", summary: "run 900612 attempt 1 failed to launch, retrying: the runner exited before the first turn", run_id: 900612, subject: "run:900612", created_at: ago(4 * MINUTE) },
  { project_id: "alpha", kind: "job_item_conflicted", summary: "job 57 item 3 did not merge: core/src/storage.rs changed under it on job/57-importer", run_id: null, subject: "job:57", created_at: ago(2 * MINUTE) },
];

/**
 * The week behind the night: ordinary daytime work, generated and seeded.
 *
 * Working hours only (07:00–20:00 UTC), because a machine that works around the clock would leave
 * the trace no silences to name. The work comes as whole sequences, the way the núcleo writes it —
 * a job's start, plan and finish under one subject, a worktree run and its release under another —
 * so a week of it is dozens of jobs in one lane, and the lane folds its routine ones. A handful of
 * exceptions are placed by hand — a job failing on Wednesday, a worktree the núcleo could not clean
 * up — so the seven-day window has something to find besides density.
 */
function weekBehind(): Omit<FeedEntry, "id">[] {
  const random = seeded(24);
  const rows: Omit<FeedEntry, "id">[] = [];
  const projects = ["alpha", "bravo", "charlie", "delta"];
  type Step = [kind: string, say: (n: number, project: string) => string, afterMinutes: number];
  const stories: { subject: (n: number) => string | null; run: boolean; steps: Step[] }[] = [
    {
      subject: (n) => `job:${n}`,
      run: false,
      steps: [
        ["job_started", (n) => `job ${n} started on job/${n}-maintenance`, 0],
        ["job_planned", (n) => `job ${n} planned 3 item(s) on job/${n}-maintenance`, 3],
        ["job_finished", (n) => `job ${n} finished \`completed\` after 3 item(s)`, 38],
      ],
    },
    {
      subject: (n) => `run:${900000 + n}`,
      run: true,
      steps: [
        ["worktree_run_completed", (n) => `worktree run ${900000 + n} completed on run/${900000 + n}-tidy`, 0],
        ["worktree_released", (n, project) => `released worktree C:/repos/${project}/.nucleos/worktrees/run-${900000 + n} + branch run/${900000 + n}-tidy`, 2],
      ],
    },
    { subject: (n) => `vcs:${n}`, run: false, steps: [["vcs_request_finished", (n) => `vcs request ${n} landed job/${n}-maintenance into main`, 0]] },
    { subject: () => null, run: false, steps: [["team_trigger_armed", () => "`morning digest` is armed for support", 0]] },
  ];
  let n = 100;
  for (let day = 7; day >= 1; day -= 1) {
    const midnight = Date.parse(new Date(NOW - day * DAY).toISOString().slice(0, 10) + "T00:00:00Z");
    rows.push({ project_id: null, kind: "email_digest", summary: "digest: 31 e-mails triaged, nothing urgent", run_id: null, subject: null, created_at: new Date(midnight + 7 * HOUR + 2 * MINUTE).toISOString() });
    for (let hour = 7; hour < 19; hour += 1) {
      const count = 1 + Math.floor(random() * 3);
      for (let i = 0; i < count; i += 1) {
        const begin = midnight + hour * HOUR + Math.floor(random() * 50) * MINUTE;
        const story = stories[Math.floor(random() * stories.length)];
        const project = projects[Math.floor(random() * projects.length)];
        n += 1;
        const owner = story.subject(n) === null ? null : project;
        for (const [kind, say, after] of story.steps) {
          const at = begin + after * MINUTE;
          if (at > NOW - 900 * MINUTE) break;
          rows.push({ project_id: owner, kind, summary: say(n, project), run_id: story.run ? 900000 + n : null, subject: story.subject(n), created_at: new Date(at).toISOString() });
        }
      }
    }
  }
  const at = (days: number, hour: number, minute: number) => {
    const midnight = Date.parse(new Date(NOW - days * DAY).toISOString().slice(0, 10) + "T00:00:00Z");
    return new Date(midnight + hour * HOUR + minute * MINUTE).toISOString();
  };
  rows.push(
    { project_id: "bravo", kind: "job_started", summary: "job 71 started on job/71-importer", run_id: null, subject: "job:71", created_at: at(5, 14, 2) },
    { project_id: "bravo", kind: "job_failed", summary: "job 71 could not start its implement node: the runner exited before the first turn", run_id: null, subject: "job:71", created_at: at(5, 14, 12) },
    { project_id: "delta", kind: "worktree_gc_failed", summary: "could not remove worktree C:/repos/delta/.nucleos/worktrees/run-900431: a file is in use", run_id: null, subject: "run:900431", created_at: at(3, 10, 40) },
    { project_id: null, kind: "email_triage_stalled", summary: "triage stalled: 4 messages could not be read after 3 attempts", run_id: null, subject: null, created_at: at(2, 16, 5) },
  );
  return rows;
}

/** Oldest first, numbered in that order, as the núcleo's row ids are. */
export const FEED_TIMELINE: FeedEntry[] = [...weekBehind(), ...NIGHT]
  .sort((a, b) => Date.parse(a.created_at) - Date.parse(b.created_at))
  .map((row, index) => ({ ...row, id: 5000 + index }));

/**
 * Where the reader left off: 21:10 the evening before, eight minutes after the last line they saw.
 *
 * `seen_at` later than `through_created_at` on purpose — the marker is when somebody looked, and
 * the line before it is merely the newest one there was to see.
 */
const SEEN_LINE = FEED_TIMELINE.find((row) => row.kind === "config_written" && row.created_at === ago(759 * MINUTE));
export const FEED_SEEN: FeedSeen = {
  through: SEEN_LINE?.id ?? null,
  through_created_at: SEEN_LINE?.created_at ?? null,
  seen_at: ago(751 * MINUTE),
};

export const HELD: PendingNotification[] = [
  {
    id: 1,
    kind: "email_arrived",
    summary: "The accountant replied about the Q3 reconciliation.",
    queued_at: ago(22 * 60_000),
    delivered_at: null,
  },
  {
    id: 2,
    kind: "run_finished",
    summary: "nucleos/job-24 finished — the gate passed on the third attempt.",
    queued_at: ago(41 * 60_000),
    delivered_at: null,
  },
  {
    id: 3,
    kind: "proposal_raised",
    summary: "Marketing wants to put a quarterly planning block in the calendar.",
    queued_at: ago(3 * 3_600_000),
    delivered_at: ago(2 * 3_600_000),
  },
];

/* ---------------------------------------------------------------- the map -- */

/**
 * A project the size of this one, so the map can be looked at under load.
 *
 * **Generated rather than written out, and the numbers are measured:**
 * `GET /projects/nucleos/map` answers with 276 modules and 1067 imports -- 3.9 a file -- across
 * communities from forty-odd files down to three. The file names are plausible rather than real;
 * only the geometry matters.
 *
 * Deterministic, like `NOW` above and for the same reason: a screenshot taken
 * twice should be the same screenshot, so the pseudo-random walk that wires the
 * imports is seeded and never `Math.random`.
 */
function seeded(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** One directory's worth of files, and how many of them there are. */
const AREAS: { dir: string; ext: string; reader: MapModule["reader"]; count: number }[] = [
  { dir: "core/src", ext: "rs", reader: "rust", count: 118 },
  { dir: "shell/src/data", ext: "ts", reader: "typescript", count: 34 },
  { dir: "shell/src/pages", ext: "tsx", reader: "typescript", count: 21 },
  { dir: "shell/src/project", ext: "tsx", reader: "typescript", count: 26 },
  { dir: "shell/src/canvas", ext: "ts", reader: "typescript", count: 15 },
  { dir: "shell/src/ui", ext: "tsx", reader: "typescript", count: 19 },
  { dir: "shell/src/app", ext: "tsx", reader: "typescript", count: 12 },
];

/**
 * Stems for the generated names, long and short both.
 *
 * The long ones are the point: a community titled `instrumentation` sits
 * sideways down a matrix column and decides how tall its header has to be, and
 * a fixture of four-letter names would never ask that question.
 */
const STEMS = [
  "job", "runs", "gate", "land", "vcs", "proposals", "scheduler", "recurrence",
  "instrumentation", "classifier", "concurrency", "credentials", "resolver",
  "council", "triage", "sessions", "worktree", "workflow_graph", "map_anchor",
  "map_join", "map_store", "map_recency", "notifications", "transcription",
  "attribution", "budget", "collision", "exclusion", "mailer", "detect",
];

function generatedMap(): ProjectMap {
  const random = seeded(20260831);
  const modules: MapModule[] = [];
  const byArea: string[][] = [];

  for (const area of AREAS) {
    const here: string[] = [];
    for (let i = 0; i < area.count; i += 1) {
      const stem = STEMS[(i * 7 + area.dir.length) % STEMS.length];
      const round = Math.floor(i / STEMS.length);
      const path = `${area.dir}/${stem}${round === 0 ? "" : `_${round + 1}`}.${area.ext}`;
      here.push(path);
      modules.push({
        path,
        reader: area.reader,
        // A little over half declare a section, which is roughly what the real
        // walk reports and is the number the header above the picture reads.
        declares: random() < 0.56,
        cites: [],
        spec: null,
        tested: random() < 0.62,
      });
    }
    byArea.push(here);
  }

  /*
    Imports: dense inside a directory, thin across. That is what makes a
    community a community -- the detector finds them from the edges and nothing
    else -- so wiring them uniformly would produce one undifferentiated blob and
    photograph a matrix this app would never draw.
  */
  const imports: MapImport[] = [];
  const seen = new Set<string>();
  const add = (from: string, to: string) => {
    if (from === to) return;
    /*
      Separated by a character no module path can contain, and written as the
      ESCAPE rather than as the byte. A raw NUL anywhere in a source file makes
      git, grep and `file` classify the whole file as binary: the byte that used
      to be here is why `refactor/nomes-em-ingles` missed a mention in this file
      and needed a commit of its own to find it, and why a merge of this file
      reported as one conflict from line 1 to the end. The string this builds is
      identical either way.
    */
    const key = `${from}\0${to}`;
    if (seen.has(key)) return;
    seen.add(key);
    imports.push({ from, to });
  };

  for (const here of byArea) {
    for (let i = 0; i < here.length; i += 1) {
      // Communities form where a group leans on a few files. Biasing the target
      // towards the front of the list gives each area two or three of those,
      // which is the shape the real graph has.
      const many = 2 + Math.floor(random() * 4);
      for (let n = 0; n < many; n += 1) {
        const to = Math.floor(random() ** 2 * here.length);
        add(here[i], here[to]);
      }
    }
  }
  for (let n = 0; n < 70; n += 1) {
    const from = byArea[Math.floor(random() * byArea.length)];
    const to = byArea[Math.floor(random() * byArea.length)];
    add(from[Math.floor(random() * from.length)], to[Math.floor(random() * to.length)]);
  }

  /*
    What no reader here understands. Real code, most of it -- the Go sidecars,
    the migrations, the stylesheets -- and the map's own measure of what it
    cannot see. Drawn as a count and never as boxes, which is why a list of
    plain paths is the whole of what this needs.
  */
  const unread: string[] = [];
  for (let i = 0; i < 190; i += 1) unread.push(`sidecars/${["echo", "email", "telegram", "web"][i % 4]}/${STEMS[i % STEMS.length]}_${i}.go`);
  for (let i = 0; i < 140; i += 1) unread.push(`core/migrations/${String(i).padStart(4, "0")}_${STEMS[i % STEMS.length]}.sql`);

  return {
    modules,
    imports,
    unread,
    foreign: [],
    seam: {
      served: [],
      calls: 0,
      matched: 0,
      computed: [],
      unmatched: [],
      opaque: [],
      uncalled: [],
    },
    junction: {
      decisions: [],
      unclaimed: [],
      unmatched: [],
      counts: {
        decisions: 0,
        declared: 0,
        ambiguous: 0,
        silent: 0,
        unnumbered: 0,
        unclaimed: modules.length - 112,
        unmatched: 112,
      },
    },
    standings: {},
    stamps: {
      settled: 0,
      partial: 0,
      never: 0,
      lapsed: 0,
      withdrawn: 0,
      guessed: 0,
      no_anchor: 0,
      untracked: 0,
      no_repository: 0,
      unwatched: 0,
      decisions: 0,
    },
    triage: {},
    triage_counts: {
      flagged: 0,
      silenced: 0,
      untriaged: 0,
      unseen: 0,
      waiting: 0,
      unchecked: 0,
    },
    git_would_not_answer: false,
    recency: { window: 200, ages: {} },
    last_triaged_at: null,
  };
}

/** Built once: the walk is deterministic, and the shell asks for it on every open. */
const MAP: ProjectMap = generatedMap();

/* -------------------------------------------------------------- the specs -- */

/**
 * What the map's picker offers to read.
 *
 * Enough of them to overflow the box -- the picker caps at `max-h-64` and
 * scrolls, and a list of three would photograph a control that never reaches
 * the state it was built for.
 */
const SPECS: string[] = [
  "2026-07-17-agenticos-foundation-and-autopilot-design",
  "2026-07-20-telegram-channel-design",
  "2026-07-28-email-pillar-design",
  "2026-07-29-autopilot-job-graph-design",
  "2026-07-29-harness-instrumentation-and-verification-design",
  "2026-07-30-pilar-de-voz-design",
  "2026-08-02-fila-vcs-design",
  "2026-08-04-trabalho-noturno-e-jobs-paralelos-design",
  "2026-08-09-canvas-da-frota-design",
  "2026-08-11-equipas-de-agentes-design",
  "2026-08-15-pilar-de-browser-design",
  "2026-08-17-novo-frontend-design",
  "2026-08-24-mapa-do-projeto-design",
  "2026-08-27-dono-da-arvore-principal-design",
];

/* ------------------------------------------------------------- the router -- */

/**
 * What this fake daemon answers, by path.
 *
 * Anything not named here answers `[]` — the shell reads forty routes and this
 * preview is about two pages. An empty list is the honest default: it is a real
 * answer the app is built to render, unlike a 500, which would put the whole
 * window into a connection state and hide the thing being looked at.
 */
/**
 * One conversation, so the composer can be photographed.
 *
 * The composer is the densest object in this app -- a text line, a microphone, four menus and a
 * send button inside one border -- and jsdom cannot see a wrapper losing its rule.
 *
 * Rooted in a project and with tools, because that is the state where every rung of the permission
 * menu is reachable -- an unrooted conversation greys three of them and would photograph as a
 * control half out of order.
 */
const CHAT_ID = "c-preview";

export const CHATS: ChatSummary[] = [
  {
    chat_id: CHAT_ID,
    title: "the permission rungs",
    brain: "cloud",
    model: null,
    effort: null,
    fallback_model: null,
    extra_dirs: [],
    turn_budget_usd: null,
    agents: [],
    system_prompt: null,
    denied_tools: [],
    cleared_after_run_id: null,
    context_window: 140000,
    created_at: "2026-08-24T09:00:00Z",
    cwd: "C:/Projects/nucleos",
    ide_session_id: null,
    first_message: "what changes between the five rungs?",
    last_activity: "2026-08-24T09:05:00Z",
    waiting: 0,
  },
];

/*
  Two more conversations, for the states a person can only otherwise see by causing them: one with a
  turn still running and two subagents under it (the Stop in the box, Kill beside it, and the agent
  map behind the "2 agents" chip), and one with no project yet and a message held (the held strip,
  and the project picker, which opens by itself). `preview/main.tsx` holds the message.
*/
export const CHAT_RUNNING_ID = "c-preview-running";
export const CHAT_HELD_ID = "c-preview-held";

CHATS.push(
  {
    ...CHATS[0],
    chat_id: CHAT_RUNNING_ID,
    title: "review the chats page",
    first_message: "put agents on reviewing the chats page before the PR",
    last_activity: "2026-08-24T09:20:00Z",
    working: true,
    activity: "working",
  },
  {
    ...CHATS[0],
    chat_id: CHAT_HELD_ID,
    title: null,
    cwd: null,
    first_message: null,
    last_activity: "2026-08-24T09:10:00Z",
  },
);

/*
  Five helpers and a shell task under one running turn, each in a different state, so the agent map
  has something to show for every one: two still working with a call in flight, two finished, one
  that failed, and a background `npm` run still going. Each subagent's own tool calls hang off it by
  `parent`, the way the daemon sends them; the orchestrator's own calls have none.
*/
const T0 = Date.parse("2026-08-24T09:19:45Z");
const at = (s: number) => new Date(T0 + s * 1000).toISOString();

function toolCall(
  id: string,
  name: string,
  detail: string,
  from: number,
  to: number | null,
  more: Record<string, unknown> = {},
) {
  return {
    name,
    detail,
    todos: [],
    id,
    parent: null as string | null,
    started_at: at(from),
    ...(to === null ? {} : { finished_at: at(to) }),
    ...more,
  };
}

function helper(id: string, detail: string, type: string, from: number, to: number | null, tokens: number) {
  return toolCall(id, "Agent", detail, from, to, {
    subagent_type: type,
    model: "claude-sonnet-5-5",
    tokens,
    task_id: `t${id.slice(-2)}`,
  });
}

function inside(parent: string, calls: ReturnType<typeof toolCall>[]) {
  return calls.map((c) => ({ ...c, parent }));
}

const RUNNING_DID = [
  toolCall("toolu_o1", "Read", "core/src/runner.rs", 1, 2),
  toolCall("toolu_o2", "Grep", "fn stop_turn", 2, 3),
  helper("toolu_a1", "Mapear o runner do daemon", "Explore", 4, 41, 31_400),
  ...inside("toolu_a1", [
    toolCall("toolu_a1_1", "Glob", "core/src/**/*.rs", 5, 6),
    toolCall("toolu_a1_2", "Grep", "spawn_turn", 6, 8),
    toolCall("toolu_a1_3", "Read", "core/src/runner.rs", 8, 12),
    toolCall("toolu_a1_4", "Read", "core/src/turns.rs", 12, 15),
    toolCall("toolu_a1_5", "Read", "core/src/live.rs", 15, 19),
  ]),
  helper("toolu_a2", "Review the shell tests", "general-purpose", 5, null, 48_900),
  ...inside("toolu_a2", [
    toolCall("toolu_a2_1", "Glob", "shell/src/**/*.test.tsx", 6, 7),
    toolCall("toolu_a2_2", "Read", "shell/src/pages/Chats.test.tsx", 7, 14),
    toolCall("toolu_a2_3", "Grep", "stopping a turn", 14, 15),
    toolCall("toolu_a2_4", "Bash", "npx vitest run src/pages/Chats.test.tsx", 16, null, { status: "running" }),
  ]),
  helper("toolu_a3", "Look for CSS regressions", "Explore", 6, null, 19_200),
  ...inside("toolu_a3", [
    toolCall("toolu_a3_1", "Grep", ".chats-topbar", 7, 8),
    toolCall("toolu_a3_2", "Read", "shell/src/pages/chats.css", 8, null),
  ]),
  helper("toolu_a4", "Write the summary for the PR", "general-purpose", 8, 30, 12_600),
  ...inside("toolu_a4", [
    toolCall("toolu_a4_1", "Bash", "git log --oneline -20", 9, 10),
    toolCall("toolu_a4_2", "Bash", "git diff --stat master", 10, 12),
    toolCall("toolu_a4_3", "Write", ".ai/local/pr-body.md", 25, 29),
  ]),
  helper("toolu_a5", "Measure the startup time", "general-purpose", 9, 22, 8_300),
  ...inside("toolu_a5", [
    toolCall("toolu_a5_1", "Bash", "scripts/run-daemon.ps1 -NoStart", 10, 21, {
      result: "error: failed to remove file nucleos-core.exe (os error 5)",
      result_failed: true,
    }),
  ]),
  toolCall("toolu_b1", "Bash", "npm run build --prefix shell", 20, null, { background: true, status: "running" }),
];

/* What each call answered. Only on the turn's own tool record, never on the transcript poll —
   the same split the daemon makes (see `ToolCall.result`). */
const RUNNING_RESULTS: Record<string, string> = {
  toolu_o1: "pub async fn run_turn(state: &AppState, chat: &Chat, asked: &str) -> Result<Turn> {\n    let session = state.sessions.open(chat).await?;\n    …",
  toolu_o2: "core/src/runner.rs:812:pub async fn stop_turn(state: &AppState, turn_id: i64) -> Result<()> {",
  toolu_a1: "O runner abre um processo por conversa e reutiliza-o entre turnos.",
  toolu_a1_1: "core/src/runner.rs\ncore/src/turns.rs\ncore/src/live.rs\ncore/src/http.rs\n… 212 more",
  toolu_a1_2: "core/src/runner.rs:640:    let child = spawn_turn(&cmd, &env)?;\ncore/src/turns.rs:88:/// spawn_turn is the only door",
  toolu_a1_3: "   640  let child = spawn_turn(&cmd, &env)?;\n   641  let mut stream = child.stdout.take().expect(\"piped\");\n   642  …",
  toolu_a1_4: "    88  /// spawn_turn is the only door into a CLI process.\n    89  pub fn spawn_turn(…",
  toolu_a1_5: "    12  pub struct LiveTurn {\n    13      pub text: String,\n    14      pub doing: Option<String>,",
  toolu_a2_1: "shell/src/pages/Chats.test.tsx\nshell/src/chats/SessionColumn.test.tsx\nshell/src/chats/AgentMap.test.tsx\n… 61 more",
  toolu_a2_2: "  4906  describe(\"stopping a turn\", () => {\n  4907    it(\"Stop interrupts the turn through the chat's own route\", …",
  toolu_a2_3: "shell/src/pages/Chats.test.tsx:4906:describe(\"stopping a turn\", () => {",
  toolu_a3_1: "shell/src/pages/chats.css:3746:.chats-topbar {\nshell/src/pages/chats.css:3771:.chats-topbar-side,",
  toolu_a4: "Resumo escrito em .ai/local/pr-body.md.",
  toolu_a4_1: "30d6e4ed merge fix/project-page-design into master\n198bc214 merge master into fix/project-page-design\n37fdfad6 fix(shell): group a Rust parent module…",
  toolu_a4_2: " shell/src/chats/AgentMap.tsx    | 214 +++++++++++++++++------\n shell/src/pages/chats.css       | 388 ++++++++++++++++++++------\n 2 files changed, 471 insertions(+), 131 deletions(-)",
  toolu_a4_3: "File created successfully at: .ai/local/pr-body.md",
};

/* What the daemon's task rows say about the same calls: the failed one is only known from here. */
const RUNNING_TASKS = [
  ["toolu_a1", "subagent", "Explore", "completed", 41, 31_400, "O runner abre um processo por conversa e reutiliza-o entre turnos."],
  ["toolu_a2", "subagent", "general-purpose", "running", null, 48_900, null],
  ["toolu_a3", "subagent", "Explore", "running", null, 19_200, null],
  ["toolu_a4", "subagent", "general-purpose", "completed", 30, 12_600, "Resumo escrito em .ai/local/pr-body.md."],
  ["toolu_a5", "subagent", "general-purpose", "failed", 22, 8_300, "The executable was in use by the daemon."],
  ["toolu_b1", "background_bash", null, "running", null, null, null],
].map(([id, kind, type, status, to, tokens, summary], i) => ({
  id: i + 1,
  chat_id: "c-preview-running",
  launched_by_run_id: 2,
  tool_use_id: id,
  task_id: null,
  kind,
  subagent_type: type,
  model: kind === "subagent" ? "claude-sonnet-5-5" : null,
  status,
  started_at: at(4 + i),
  finished_at: to === null ? null : at(to as number),
  total_tokens: tokens,
  cost_usd: null,
  summary,
}));

export const CHAT_RUNNING_TURNS = [
  {
    id: 2,
    asked: "put agents on reviewing the chats page before the PR",
    answer: null,
    error: null,
    status: "running",
    cost_usd: null,
    answered_by: "cloud",
    session_id: "s-preview-running",
    created_at: "2026-08-24T09:19:45Z",
    did: RUNNING_DID,
    images: [],
    thought: [],
    thought_tokens: null,
    context_fill: 41_200,
    context_window: 140000,
    compacted: false,
    relayed_from_chat_id: null,
    relayed_from_title: null,
    relayed_to: [],
  },
];

export const CHAT_TURNS = [
  {
    id: 1,
    asked: "what changes between the five rungs?",
    answer:
      "Manual asks before anything that changes something. Edit automatically takes the edits ahead of time. " +
      "Plan answers with a plan. Auto runs what the rules recognise. Bypass does not ask.",
    error: null,
    status: "completed",
    cost_usd: 0.02,
    answered_by: "cloud",
    session_id: "s-preview",
    created_at: "2026-08-24T09:05:00Z",
    did: [],
    images: [],
    thought: [],
    thought_tokens: null,
    context_fill: null,
    context_window: 140000,
    compacted: false,
    relayed_from_chat_id: null,
    relayed_from_title: null,
    relayed_to: [],
  },
];

/*
  Two routes and not one, because two pickers read this list and the second one only exists for the
  half the first barely uses. The chat window draws the whole menu; the judge picker on the
  inspector's rules view draws the LOCAL and HOSTED rows and nothing else — a cloud judge would
  answer through the CLI, and a CLI launched to answer a hook would re-enter it. A cloud-only
  fixture photographs that control with an empty menu, which is a real state and the least
  informative one to look at.

  `gemma3` is deliberately not installed: it is the one row that is listed and not selectable, and
  a shot is the only place that distinction is visible at all.
*/
export const CHAT_MODELS = {
  choices: [
    { id: "sonnet", label: "Sonnet 5", brain: "cloud", efforts: [] },
    {
      id: "opus",
      label: "Opus 5",
      brain: "cloud",
      efforts: ["low", "medium", "high", "xhigh", "max"],
    },
    { id: "qwen3:8b", label: "Qwen 3 8B", brain: "local", efforts: [], installed: true },
    { id: "gemma3:12b", label: "Gemma 3 12B", brain: "local", efforts: [], installed: false },
    { id: "moonshotai/kimi-k2", label: "Kimi K2", brain: "openrouter", efforts: [] },
  ],
  configured: "sonnet",
  efforts: ["low", "medium", "high", "xhigh", "max"],
};

const RUN_DETAIL = {
  id: 1,
  project_id: "alpha",
  status: "completed",
  gate_status: "passed",
  gate_exit_code: 0,
  gate_output: null,
  exit_code: 0,
  stdout: "Checked the changed files.\nThe gate passed.",
  stderr: null,
  session_id: "s-preview",
  cost_usd: 0.0412,
  input_tokens: 18_400,
  output_tokens: 2_100,
  cache_read_tokens: 96_000,
  num_turns: 7,
  context_fill: 132_000,
  steerable: false,
  successor_run_id: null,
  // The prompt budget's two halves: what the daemon wrote, and the CLI's own residual.
  authored_prompt_estimate: 2_400,
  cli_own_estimate: 18_600,
  // A shadow-mode router: it advised something cheaper than what ran.
  runner: "claude",
  model: "sonnet",
  effort: "high",
  route_mode: "shadow",
  route_decision_id: "7",
  advised_runner: "claude",
  advised_model: "haiku",
  advised_effort: "low",
  route_failed: null,
  // A loose run is a chain of one: its own leg.
  lineage: [
    { id: 1, status: "completed", num_turns: 7, started_at: null, ended_at: null, ended_because: null, gate_status: "passed", gate_exit_code: 0, exit_code: 0 },
  ],
  lineage_truncated: false,
  part_of: null,
} satisfies RunDetail;

/*
 * Four costs are deliberately absent, including two finished runs: recording a
 * cost is not guaranteed. Two excerpts are long enough to wrap, because a list
 * that only sees short prompts has not been asked about its reading width.
 */
const RUN_INDEX: RunSearchResult[] = [
  { id: 1, project_id: "alpha", status: "completed", mode: "real", created_at: ago(5 * 60_000), completed_at: ago(60_000), cost_usd: 0.0412, prompt_excerpt: "Check the changed files, run the selected gate, and summarise the result for the release note." },
  { id: 2, project_id: "bravo", status: "running", mode: "real", created_at: ago(10 * 60_000), completed_at: null, cost_usd: null, prompt_excerpt: "Trace the approval queue delay and prepare a small, reversible fix.", runner: "claude", model: "sonnet", effort: "high", route_mode: "shadow", route_decision_id: "7", advised_runner: "claude", advised_model: "haiku", advised_effort: "low", route_failed: null },
  { id: 3, project_id: "charlie", status: "awaiting_approval", mode: "shadow", created_at: ago(18 * 60_000), completed_at: null, cost_usd: null, prompt_excerpt: "Review the proposed dependency update before it changes the build image." },
  { id: 4, project_id: "delta", status: "superseded", mode: "worktree", created_at: ago(32 * 60_000), completed_at: ago(30 * 60_000), cost_usd: 0.0084, prompt_excerpt: "Map the incoming request to the owning team and queue the first safe step." },
  { id: 5, project_id: null, status: "failed", mode: "real", created_at: ago(3 * 3_600_000), completed_at: ago(2 * 3_600_000), cost_usd: 0.0167, prompt_excerpt: "Reproduce the sidecar handshake failure with the production-shaped configuration." },
  { id: 6, project_id: null, status: "cancelled", mode: "real", created_at: ago(7 * 3_600_000), completed_at: ago(6 * 3_600_000), cost_usd: 0.0031, prompt_excerpt: "Stop the duplicate migration review after the owner chose the newer branch." },
  { id: 7, project_id: null, status: "timed_out", mode: "real", created_at: ago(13 * 3_600_000), completed_at: ago(11 * 3_600_000), cost_usd: null, prompt_excerpt: "Investigate why the preview service keeps returning an empty list to otherwise healthy screens." },
  { id: 8, project_id: "alpha", status: "completed", mode: "real", created_at: ago(26 * 3_600_000), completed_at: ago(25 * 3_600_000), cost_usd: 0.0289, prompt_excerpt: "Add the missing status label to the activity summary." },
  { id: 9, project_id: "bravo", status: "failed", mode: "shadow", created_at: ago(2 * DAY), completed_at: ago(47 * 3_600_000), cost_usd: 0.0195, prompt_excerpt: "Compare the changed policy with the current queue limits and report conflicts." },
  { id: 10, project_id: "charlie", status: "cancelled", mode: "real", created_at: ago(3 * DAY), completed_at: ago(71 * 3_600_000), cost_usd: 0.0062, prompt_excerpt: "Prepare a recovery checklist for the paused integration." },
  { id: 11, project_id: "delta", status: "interrupted", mode: "worktree", created_at: ago(4 * DAY), completed_at: ago(95 * 3_600_000), cost_usd: null, prompt_excerpt: "Refine the dashboard hierarchy so the queue state remains legible when several teams are blocked at once and the operator needs the cause before the chronology." },
  { id: 12, project_id: null, status: "completed", mode: "real", created_at: ago(5 * DAY), completed_at: ago(119 * 3_600_000), cost_usd: 0.0528, prompt_excerpt: "Document the observed retry pattern, including the handoff signals that distinguish a delayed worker from a run that has silently stopped making progress." },
];

const ROUTE_REPORT = {
  days: 30,
  runs: 42,
  shadow: 36,
  apply: 6,
  advised: 33,
  shadow_advised: 28,
  matched: 21,
  pairs: [
    { runner: "claude", model: "sonnet", effort: "high", advised_runner: "claude", advised_model: "haiku", advised_effort: "low", runs: 9, passed: 8, failed: 1 },
    { runner: "claude", model: "opus", effort: "high", advised_runner: "claude", advised_model: "sonnet", advised_effort: "medium", runs: 3, passed: 3, failed: 0 },
  ],
};

const RUN_STOP = {
  run_id: 1,
  status: "completed",
  kind: "completed",
  summary: "The run completed after the gate passed.",
  decisions_recorded: true,
  gate: null,
  timeout: null,
  leading_up: [],
  exit_code: 0,
  stderr_tail: null,
  successor_run_id: null,
} satisfies RunStop;

const RUN_TAIL = { text: "", next: 0, live: false } satisfies RunTailChunk;

/**
 * A run still going, the case the live tail exists for: run 2, with a tail in the runner's own
 * stream-json — envelopes, a tool result printed twice, the thinking-token estimate — so the shot
 * shows the readable view against the wire it has to read, not against tidy text.
 */
const LIVE_RUN_DETAIL = {
  ...RUN_DETAIL,
  id: 2,
  project_id: "bravo",
  status: "running",
  gate_status: null,
  gate_exit_code: null,
  exit_code: null,
  stdout: null,
  cost_usd: null,
  num_turns: null,
  session_id: "6ea4f44e-a137-4b99-ae21-211a852c7439",
  lineage: [
    { id: 2, status: "running", num_turns: null, started_at: null, ended_at: null, ended_because: null, gate_status: null, gate_exit_code: null, exit_code: null },
  ],
} satisfies RunDetail;

const LIVE_TAIL_TEXT = [
  { type: "system", subtype: "init", model: "claude-sonnet-5-5", session_id: "6ea4f44e" },
  {
    type: "assistant",
    message: {
      content: [
        { type: "text", text: "I'll start by checking which processes hold the approval queue's lock." },
        { type: "tool_use", id: "toolu_1", name: "Bash", input: { command: "ps -ef | grep nucleos", description: "List the daemon's processes" } },
      ],
    },
  },
  {
    type: "user",
    message: { content: [{ type: "tool_result", tool_use_id: "toolu_1", content: "     PID    PPID    PGID     WINPID   TTY  UID    STIME COMMAND\n    1412       1    1412      10988  ?    197609 17:31:02 /c/Projects/nucleos/nucleos-core\n    1530    1412    1412      11204  ?    197609 17:31:04 /usr/bin/git", is_error: false }] },
    tool_use_result: { stdout: "PID PPID ..." },
  },
  { type: "system", subtype: "thinking_tokens", estimated_tokens: 50 },
  {
    type: "assistant",
    message: {
      content: [
        { type: "tool_use", id: "toolu_2", name: "Read", input: { file_path: "core/src/queue.rs" } },
      ],
    },
  },
  {
    type: "user",
    message: { content: [{ type: "tool_result", tool_use_id: "toolu_2", content: Array.from({ length: 14 }, (_, at) => `${at + 1}\tfn line_${at + 1}() {}`).join("\n"), is_error: false }] },
  },
  {
    type: "assistant",
    message: { content: [{ type: "text", text: "The lock is taken in `admit` and released only on the success path — an early return leaves it held. The fix is a guard that drops it on every path." }] },
  },
]
  .map((line) => JSON.stringify(line))
  .join("\n") + "\n";

const EMAIL_DETAIL = {
  id: 1,
  from_addr: "mira.chen@example.com",
  from_name: "Mira Chen",
  subject: "Tuesday planning notes",
  received_at: ago(18 * 60 * 1000),
  triage_class: "action",
  triage_summary: "The team needs a reply with the agreed delivery date.",
  triaged_at: ago(14 * 60 * 1000),
  model_class: "action",
  priority_rule: null,
  body_text: "Hi team,\n\nCould you confirm the delivery date from today's planning session?\n\nThanks,\nMira",
  has_attachments: 1,
  sender_verdict: "pin",
  attachments: [
    { position: 0, filename: "planning-2026-09-15.pdf", mime_type: "application/pdf", size_bytes: 482_113 },
    { position: 1, filename: "delivery-dates.xlsx", mime_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", size_bytes: 18_944 },
  ],
} satisfies EmailDetail;

/**
 * The web archive: four pages, so the list and the reader can be looked at with something in them.
 * One is quarantined (its content is the local model's banner and summary, verbatim), one was
 * redirected, and one has no title — the row then falls back to its url.
 */
const WEB_PAGES = [
  {
    id: 1,
    requested_url: "https://docs.rs/sqlx/latest/sqlx/",
    final_url: "https://docs.rs/sqlx/latest/sqlx/",
    host: "docs.rs",
    title: "sqlx — Rust SQL toolkit",
    byline: null,
    content_md:
      "The async SQL toolkit for Rust.\n\nCompile-time checked queries without a DSL. Supports PostgreSQL, MySQL and SQLite.\n\n## Pools\n\nA `Pool` holds a set of connections and hands one out per query; it is cheap to clone and meant to be shared.",
    extract_status: "article",
    trust_at_fetch: "raw",
    trust_rule: "owner-allowlisted",
    bytes: 18_420,
    fetched_at: ago(4 * HOUR),
  },
  {
    id: 2,
    requested_url: "https://docs.rs/git2/latest/git2/struct.Repository.html",
    final_url: "https://docs.rs/git2/latest/git2/struct.Repository.html",
    host: "docs.rs",
    title: "Repository in git2",
    byline: null,
    content_md: "An owned git repository, representing all state associated with the underlying filesystem.",
    extract_status: "article",
    trust_at_fetch: "raw",
    trust_rule: "owner-allowlisted",
    bytes: 9_310,
    fetched_at: ago(51 * MINUTE),
  },
  {
    id: 3,
    requested_url: "https://t.co/x7Qa",
    final_url: "https://blog.example.net/2026/09/sqlite-wal-in-practice",
    host: "blog.example.net",
    title: "SQLite WAL mode in practice",
    byline: "M. Okafor",
    content_md:
      "[quarantined — summarised by the local model; the page itself never reached an agent]\n\n- WAL lets readers proceed while one writer appends.\n- Checkpoints fold the log back; a long reader can stall them.\n- `busy_timeout` matters more than pool size.",
    extract_status: "fallback",
    trust_at_fetch: "quarantined",
    trust_rule: "default-quarantine",
    bytes: 41_877,
    fetched_at: ago(2 * DAY),
  },
  {
    id: 4,
    requested_url: "https://tauri.app/reference/config/",
    final_url: "https://tauri.app/reference/config/",
    host: "tauri.app",
    title: null,
    byline: null,
    content_md: "Configuration reference for tauri.conf.json.",
    extract_status: "article",
    trust_at_fetch: "raw",
    trust_rule: "owner-allowlisted",
    bytes: 63_002,
    fetched_at: ago(5 * DAY),
  },
];

const webHit = (p: (typeof WEB_PAGES)[number]) => ({
  id: p.id,
  final_url: p.final_url,
  host: p.host,
  title: p.title,
  snippet: p.content_md.replace(/^\[[^\]]*\]\s*/, "").split("\n")[0],
  trust_at_fetch: p.trust_at_fetch,
  fetched_at: p.fetched_at,
});

/**
 * The contacts roster, drawn so its cards hold deliberately unequal content: every badge plus
 * the human-linked unmerge button on one, nothing at all and no name on another, a name and an
 * address long enough to wrap. The cards must still come out one height — the shot `80-contacts`
 * exists to show it. `contact_id` 3 appears twice, which is what a merge IS on this wire.
 */
const CONTACTS = [
  { address: "mira.chen@example.com", contact_id: 1, linked_by: "implicit", display_name: "Mira Chen", messages_in: 42, outbound_ever: 1, first_seen: ago(120 * DAY), last_seen: ago(18 * MINUTE), verdict: "pin" },
  { address: "noreply@notifications.example.net", contact_id: 2, linked_by: "implicit", display_name: null, messages_in: 3, outbound_ever: 0, first_seen: ago(9 * DAY), last_seen: ago(DAY), verdict: null },
  { address: "ana.silva@example.com", contact_id: 3, linked_by: "human", display_name: "Ana Silva", messages_in: 17, outbound_ever: 1, first_seen: ago(60 * DAY), last_seen: ago(3 * HOUR), verdict: "pin" },
  { address: "ana@silva-arquitectos.example.pt", contact_id: 3, linked_by: "implicit", display_name: "Ana Silva", messages_in: 5, outbound_ever: 0, first_seen: ago(30 * DAY), last_seen: ago(4 * DAY), verdict: null },
  { address: "accounts.receivable.department@contabilidade-silva-e-associados.example.pt", contact_id: 4, linked_by: "implicit", display_name: "Silva & Associates Accounting, Accounts Receivable Department", messages_in: 8, outbound_ever: 1, first_seen: ago(200 * DAY), last_seen: ago(2 * HOUR), verdict: null },
  { address: "deals@shop.example.com", contact_id: 5, linked_by: "implicit", display_name: "Shop Deals", messages_in: 96, outbound_ever: 0, first_seen: ago(300 * DAY), last_seen: ago(5 * HOUR), verdict: "mute" },
  { address: "joao@example.org", contact_id: 6, linked_by: "implicit", display_name: "João", messages_in: 1, outbound_ever: 0, first_seen: ago(2 * DAY), last_seen: ago(2 * DAY), verdict: null },
];

/**
 * Two identity questions: an ordinary one, and one whose two sides carry opposite verdicts, so
 * the conflict note shows before either button is pressed.
 */
const CONTACT_MERGES = [
  {
    proposal_id: 41,
    reasoning: "Both addresses signed their mail \"João Pereira\" this week, and one replied in the other's thread.",
    created_at: ago(5 * HOUR),
    keep: { contact_id: 6, addresses: ["joao@example.org"], display_name: "João", messages_in: 1, verdict: null },
    absorb: { contact_id: 7, addresses: ["joao.pereira@work.example.com"], display_name: "João Pereira", messages_in: 12, verdict: null },
  },
  {
    proposal_id: 42,
    reasoning: "Same display name and the same phone number in the signature.",
    created_at: ago(DAY),
    keep: { contact_id: 1, addresses: ["mira.chen@example.com"], display_name: "Mira Chen", messages_in: 42, verdict: "pin" },
    absorb: { contact_id: 8, addresses: ["m.chen@personal.example.org"], display_name: "Mira C.", messages_in: 4, verdict: "mute" },
  },
];

/**
 * The inbound queue, drawn to carry every fact a row can state at once: each of the five
 * classes, a message triage has not reached (`null`, which must NOT read as `noise`), both
 * sender verdicts, an attachment, a subject long enough to wrap, and one with no subject at
 * all. A queue of five tidy rows photographs none of the ways a row goes wrong.
 */
const MAIL_QUEUE = [
  { id: 1, from_addr: "mira.chen@example.com", from_name: "Mira Chen", subject: "Tuesday planning notes", received_at: ago(18 * MINUTE), triage_class: "action", triage_summary: "The team needs a reply with the agreed delivery date.", triaged_at: ago(14 * MINUTE), has_attachments: 1, sender_verdict: "pin" },
  { id: 2, from_addr: "accounts@contabilidade.pt", from_name: "Silva Accounting", subject: "Q3 reconciliation — still blocked on the missing invoices, second request", received_at: ago(2 * HOUR), triage_class: "urgent", triage_summary: "The accountant cannot close Q3 until invoices 2291 and 2304 are sent; this is the second time they have asked.", triaged_at: ago(2 * HOUR - 4 * MINUTE), has_attachments: 0, sender_verdict: null },
  { id: 3, from_addr: "noreply@github.com", from_name: "GitHub", subject: "[nucleos] Dependabot opened 3 pull requests", received_at: ago(3 * HOUR), triage_class: null, triage_summary: null, triaged_at: null, has_attachments: 0, sender_verdict: null },
  { id: 4, from_addr: "newsletter@rustweekly.dev", from_name: null, subject: "This Week in Rust 612", received_at: ago(5 * HOUR), triage_class: "noise", triage_summary: null, triaged_at: ago(5 * HOUR - 3 * MINUTE), has_attachments: 0, sender_verdict: "mute" },
  { id: 5, from_addr: "joao.pereira@example.pt", from_name: "João Pereira", subject: null, received_at: ago(9 * HOUR), triage_class: "info", triage_summary: "Confirms the office is closed on Friday for the holiday.", triaged_at: ago(9 * HOUR - 2 * MINUTE), has_attachments: 0, sender_verdict: null },
  { id: 6, from_addr: "scanner@office.local", from_name: "Office scanner", subject: "Scanned document 0042", received_at: ago(DAY + 2 * HOUR), triage_class: "failed", triage_summary: null, triaged_at: ago(DAY + HOUR), has_attachments: 1, sender_verdict: null },
  { id: 7, from_addr: "support@hosting.example", from_name: "Hosting Support", subject: "Scheduled maintenance on 28 September", received_at: ago(2 * DAY), triage_class: "info", triage_summary: "Twenty minutes of downtime on the 28th from 02:00 UTC; nothing to do.", triaged_at: ago(2 * DAY - 5 * MINUTE), has_attachments: 0, sender_verdict: null },
] satisfies QueuedEmail[];

/** Enabled and armed, with nothing stopping local triage — the ordinary state, and the one read most. */
const EMAIL_CONFIG = {
  enabled: true,
  armed: true,
  host: "imap.example.com",
  username: "dudas",
  mailbox: "INBOX",
  sent_mailbox: "Sent",
  poll_interval_secs: 300,
  notify_classes: ["urgent"],
  digest_hour_utc: 7,
  retain_bodies_days: 30,
  local_triage_disabled: null,
} satisfies EmailConfigView;

const STRING_LIST_SCHEMA: SchemaNode = { type: "array", items: { type: "string" } };

/**
 * The machine settings documents the Settings tab and the Channels details edit, with the schema the
 * núcleo would serve beside each. A PUT stores the body and bumps the version, so a save in the preview
 * reads back; nothing survives a reload.
 */
const PREVIEW_SETTINGS: Record<string, { schema: SchemaNode; body: Record<string, unknown>; version: number }> = {
  email: {
    version: 3,
    body: {
      enabled: EMAIL_CONFIG.enabled,
      host: EMAIL_CONFIG.host,
      username: EMAIL_CONFIG.username,
      mailbox: EMAIL_CONFIG.mailbox,
      sent_mailbox: EMAIL_CONFIG.sent_mailbox,
      poll_interval_secs: EMAIL_CONFIG.poll_interval_secs,
      notify_classes: EMAIL_CONFIG.notify_classes,
      digest_hour_utc: EMAIL_CONFIG.digest_hour_utc,
      retain_bodies_days: EMAIL_CONFIG.retain_bodies_days,
    },
    schema: {
      type: "object",
      properties: {
        enabled: { type: "boolean", title: "Enabled" },
        host: { type: "string", title: "Host" },
        username: { type: "string", title: "Username" },
        mailbox: { type: "string", title: "Mailbox" },
        sent_mailbox: { type: ["string", "null"], title: "Sent mailbox" },
        poll_interval_secs: { type: "integer", title: "Poll interval (s)", minimum: 30 },
        notify_classes: { ...STRING_LIST_SCHEMA, title: "Notify classes" },
        digest_hour_utc: { type: "integer", title: "Digest hour (UTC)", minimum: 0, maximum: 23 },
        retain_bodies_days: { type: "integer", title: "Retain bodies (days)", minimum: 0 },
      },
    },
  },
  voice: {
    version: 2,
    body: {
      hotkey: "Ctrl+Shift+D",
      memo_hotkey: "Ctrl+Shift+M",
      cleanup_model: "local/whisper-cleanup",
      cleanup_prompt: "Tidy the transcript. Keep the words; drop the ums.",
      retain_dictations_days: 30,
      max_capture_seconds: 120,
      max_body_bytes: 8 * 1024 * 1024,
      hints: ["NucleOS", "núcleo", "worktree", "autopilot", "sidecar"],
    },
    schema: {
      type: "object",
      properties: {
        hotkey: { type: "string", title: "Hotkey" },
        memo_hotkey: { type: "string", title: "Memo hotkey" },
        cleanup_model: { type: ["string", "null"], title: "Cleanup model" },
        cleanup_prompt: { type: "string", title: "Cleanup prompt" },
        retain_dictations_days: { type: "integer", title: "Retain dictations (days)", minimum: 0 },
        max_capture_seconds: { type: "integer", title: "Max capture (s)", minimum: 1 },
        max_body_bytes: { type: "integer", title: "Max body (bytes)", minimum: 1 },
        hints: { ...STRING_LIST_SCHEMA, title: "Hints" },
      },
    },
  },
  calendar: {
    version: 1,
    body: {
      default_tz: "Europe/Lisbon",
      working_hours_start: "09:00",
      working_hours_end: "18:00",
      working_weekdays: ["mon", "tue", "wed", "thu", "fri"],
    },
    schema: {
      type: "object",
      properties: {
        default_tz: { type: "string", title: "Default timezone" },
        working_hours_start: { type: "string", title: "Working hours start" },
        working_hours_end: { type: "string", title: "Working hours end" },
        working_weekdays: { ...STRING_LIST_SCHEMA, title: "Working weekdays" },
      },
    },
  },
};

/**
 * Every supervised sidecar, and the second half of `/health/readout`'s story above.
 *
 * That readout says `browser_sidecar` is down; until this existed the Sidecars panel beneath it read
 * "no sidecar is registered", which is a daemon with no sidecars rather than a daemon with a sidecar
 * that will not start — the empty-list fall-through telling a different story from the row above it.
 *
 * The SUPERVISOR's keys (`sidecar.rs:16-20`), not the readout's row names: `/sidecars` answers about
 * processes and `/health/readout` about pillars. Telegram is absent on purpose — the readout has it
 * `disabled`, nothing supervises it, and a sidecar list that invented a row for it would contradict
 * the row above.
 */
/**
 * Snapshots, named the way `backup.rs` names them (`nucleos-<UTC stamp>-<seq>.db`), newest first,
 * with one that predates version stamping so the "unknown" migration has a row to show on.
 */
/** `backup.rs`'s file name for a snapshot taken `ms` ago — the stamp is what the page dates it by. */
function snapshotName(ms: number, sequence = 0, auto = false): string {
  const stamp = ago(ms).replace(/[-:]/g, "").replace(/\.\d+Z$/, "");
  return `${auto ? "auto-" : ""}nucleos-${stamp}.000000000Z-${String(sequence).padStart(4, "0")}.db`;
}

const BACKUPS: BackupInfo[] = [
  { name: snapshotName(7 * HOUR), kind: "manual", migration_version: 64, size_bytes: 18_874_368 },
  { name: snapshotName(DAY + 7 * HOUR, 0, true), kind: "auto", migration_version: 64, size_bytes: 18_612_224 },
  { name: snapshotName(2 * DAY + 2 * HOUR, 1), kind: "manual", migration_version: 63, size_bytes: 18_350_080 },
  { name: snapshotName(2 * DAY + 7 * HOUR), kind: "manual", migration_version: 63, size_bytes: 18_087_936 },
  { name: snapshotName(15 * DAY), kind: "manual", migration_version: null, size_bytes: 15_204_352 },
];

/** What the database and its folders occupy: a mostly-full file with some pages to give back. */
const STORAGE: StorageReport = {
  db_bytes: 440_401_920,
  wal_bytes: 4_194_304,
  page_size: 4096,
  page_count: 107_520,
  freelist_count: 4_650,
  reclaimable_bytes: 19_046_400,
  backups_bytes: 92_274_688,
  files_bytes: 318_767_104,
  logs_bytes: 8_388_608,
  loose_bytes: 0,
  auto_backup_last: ago(DAY + 7 * HOUR),
  compaction_pending: false,
};

/** This machine's settings files, a few written and most not — the honest state of a new install. */
const CHANNEL_TELEGRAM_WHAT =
  "the Telegram channel's own settings: the doctrine it answers under and the project topics it posts in, and `stream_edits` (a live progress preview made by editing the acknowledgement; on by default, `false` turns it off); the bot token is stored here too";

const MACHINE_AREAS: [area: string, what: string, contents: string | null][] = [
  ["email", "Which mailbox the e-mail pillar reads, and how often.", "host: imap.example.com\nusername: me@example.com\nmailbox: INBOX\npoll_interval_secs: 120\n"],
  ["voice", "Dictation hotkeys, the clean-up model and how long recordings are kept.", "hotkey: Ctrl+Alt+Space\nretain_dictations_days: 14\n"],
  ["calendar", "Working hours and the default timezone.", 'default_tz: Europe/Lisbon\nworking_hours_start: "09:00"\nworking_hours_end: "18:00"\n'],
  ["web", "The search provider and how many results a query returns.", null],
  ["browser", "Which browser driver the browser pillar starts.", "driver: chrome\n"],
  ["channels/telegram", CHANNEL_TELEGRAM_WHAT, null],
  ["github", "Which account `gh` acts as.", null],
  ["council", "Who sits on the council and how votes are counted.", null],
  ["models", "Which model each phase uses.", null],
];

/** What the `/config/machine` fixture answers. It goes with the fixture, when `answerSettings` replaces it. */
export interface PreviewMachineConfig {
  root: string;
  root_display: string;
  settings: {
    path: string;
    display: string;
    area: string;
    what: string;
    takes_effect: string;
    exists: boolean;
    valid: boolean;
    problem: string | null;
    at_startup: { valid: boolean; problem: string | null };
    contents: string | null;
    resolved: string;
  }[];
}

const MACHINE_CONFIG: PreviewMachineConfig = {
  root: "C:/Users/owner/.nucleos",
  root_display: "~/.nucleos",
  settings: MACHINE_AREAS.map(([area, what, contents]) => ({
    path: `${area}.yaml`,
    display: `~/.nucleos/${area}.yaml`,
    area,
    what,
    takes_effect: "when the daemon restarts",
    exists: contents !== null,
    valid: true,
    problem: null,
    at_startup: { valid: true, problem: null },
    contents,
    resolved: `C:/Users/owner/.nucleos/${area}.yaml`,
  })),
};

const MACHINE_SECRETS: MachineSecret[] = [
  { key: "email-password", area: "email", what: "the IMAP password", present: true },
  { key: "telegram-token", area: "channels/telegram", what: "the bot's token", present: false },
  { key: "github-token", area: "github", what: "the token gh is handed", present: false },
  { key: "web-search-api-key", area: "web", what: "the search provider's key", present: true },
];

/** One family silenced, one kind overridden, and a kind no family claims. */
const NOTIFY_POLICY: NotifyPolicy = {
  families: [{ selector: "worktree_", enabled: false }],
  kinds: [{ selector: "job_gc_failed", enabled: false }],
};

/** The channel readout: telegram online and homed on a thread, discord a fixture-only offline second channel. */
export const CHANNELS: ChannelsReadout = {
  contract_version: "1.0.0",
  primary: "telegram",
  routing: { state: "ok" },
  channels: [
    {
      id: "telegram",
      kind: "telegram",
      label: "Telegram",
      health_row: "telegram_sidecar",
      configured: true,
      missing_secrets: [],
      settings_area: "channels/telegram",
      state: "online",
      since: ago(3 * HOUR),
      adapter: { contract_version: "1.0.0" },
      capabilities: {
        buttons: true, edit: true, typing: true, threads: true, reply_to: true,
        max_text: 4096,
        media_in: ["audio", "image", "file"],
        media_out: ["image", "file", "audio"],
      },
      home: { conversation_ref: "-100123:5", kind: "thread", parent: "-100123", sender_ref: "4242" },
      identities: { senders: 1, conversations: 3 },
      pairing: null,
      outbox: { pending: 0, leased: 0, failed: 1, oldest_due_at: null },
      drops: { unknown_sender: 3, pairing_failures: 0, counted_since: ago(5 * HOUR) },
    },
    {
      id: "discord",
      kind: "discord",
      label: "Discord",
      health_row: "discord_sidecar",
      configured: true,
      missing_secrets: [],
      settings_area: "channels/discord",
      state: "offline",
      since: ago(2 * HOUR),
      adapter: { contract_version: "1.0.0" },
      capabilities: {
        buttons: false, edit: true, typing: true, threads: false, reply_to: true,
        max_text: 2000,
        media_in: ["image", "file"],
        media_out: ["image", "file"],
      },
      home: null,
      identities: { senders: 0, conversations: 0 },
      pairing: null,
      outbox: { pending: 0, leased: 0, failed: 0, oldest_due_at: null },
      drops: { unknown_sender: 0, pairing_failures: 0, counted_since: ago(5 * HOUR) },
    },
  ],
};

/** Telegram shows one category in each state; any other channel does not support topics. */
export const CHANNEL_TOPICS: Record<string, ChannelTopics> = {
  telegram: {
    supported: true,
    topics_auto: true,
    topics: [
      { category: "trabalho", state: "active", reason: null },
      { category: "verificacao", state: "creating", reason: null },
      { category: "limpeza", state: "stale", reason: null },
      { category: "falhas", state: "unavailable", reason: "no_rights" },
      { category: "outros", state: null, reason: null },
    ],
  },
};

export const CHANNEL_IDENTITIES: Record<string, ChannelIdentities> = {
  telegram: {
    channel: "telegram",
    home: "-100123:5",
    identities: [
      {
        sender_ref: "4242",
        sender_name: "Duarte",
        role: "owner",
        conversations: [
          { conversation_ref: "-100123", kind: "group", parent: null, home: false, covers_threads: true, created_at: "2026-10-12T18:02:11Z" },
          { conversation_ref: "-100123:5", kind: "thread", parent: "-100123", home: true, covers_threads: false, created_at: "2026-10-12T18:02:11Z" },
          { conversation_ref: "4242", kind: "private", parent: null, home: false, covers_threads: false, created_at: "2026-10-14T09:15:40Z" },
        ],
      },
    ],
    projects: [{ project_id: "alpha", conversation_ref: "-100123:7" }],
  },
  discord: { channel: "discord", home: null, identities: [], projects: [] },
};

export const PAIRING_CODE: PairingCode = {
  code: "482913",
  command: "/pair 482913",
  expires_at: new Date(NOW + 10 * MINUTE).toISOString(),
  attempts_left: 5,
};

/** Both states at once, by channel: the mock keeps no state, so each stays photographable. */
export const PAIRING_STATUS: Record<string, PairingStatus> = {
  telegram: { state: "waiting", expires_at: new Date(NOW + 10 * MINUTE).toISOString(), attempts_left: 5 },
  discord: {
    state: "paired",
    paired_at: ago(MINUTE),
    identity: {
      sender_ref: "7001", sender_name: "Duarte", conversation_ref: "7001",
      conversation_kind: "private", parent: null, home: true,
    },
  },
};

/** Telegram overrides one family and one kind over the default; discord is dormant with none. */
export const CHANNEL_NOTIFY_POLICY: Record<string, ChannelNotifyPolicy> = {
  telegram: {
    channel: "telegram",
    primary: true,
    default: NOTIFY_POLICY,
    overrides: {
      families: [{ selector: "worktree_", enabled: true }],
      kinds: [{ selector: "run_failed", enabled: false }],
    },
    resolved: {
      families: [{ selector: "worktree_", enabled: true }],
      kinds: [{ selector: "job_gc_failed", enabled: false }, { selector: "run_failed", enabled: false }],
    },
  },
  discord: {
    channel: "discord",
    primary: false,
    default: NOTIFY_POLICY,
    overrides: { families: [], kinds: [] },
    resolved: NOTIFY_POLICY,
  },
};

const NOTIFY_KINDS: string[] = [
  "job_started", "job_failed", "job_gc_failed", "run_started", "run_finished", "run_failed",
  "worktree_created", "worktree_pruned", "judge_verdict", "vcs_merged", "vcs_conflict",
  "council_convened", "schedule_reminder", "email_needs_reply", "team_handoff", "web.search_failed",
  "config_written",
];

const API_TOKENS: ApiTokenSummary[] = [
  { name: "phone-shortcuts", level: "read-only", created_at: ago(23 * DAY) },
  { name: "ci-runner", level: "run-creating", created_at: ago(7 * DAY) },
  { name: "home-assistant", level: "read-only", created_at: ago(3 * DAY) },
  { name: "admin-laptop", level: "admin", created_at: ago(36 * DAY) },
];

const PII: PiiTallyRow[] = [
  { column: "contacts.email", class: "email", count: 412 },
  { column: "contacts.phone", class: "phone", count: 287 },
  { column: "mail.body_text", class: "email", count: 1_934 },
  { column: "mail.body_text", class: "phone", count: 211 },
  { column: "mail.body_text", class: "iban", count: 9 },
];

const SIDECARS: SidecarState[] = [
  {
    name: "echo",
    state: "running",
    started_at: ago(26 * 3600_000),
    last_failure: null,
    last_failure_at: null,
    restarts: 0,
    last_line: null,
    last_line_at: null,
  },
  {
    name: "email",
    state: "running",
    started_at: ago(26 * 3600_000),
    last_failure: null,
    last_failure_at: null,
    restarts: 1,
    last_line: "email: polled INBOX, 3 new",
    last_line_at: ago(5 * 60_000),
  },
  {
    name: "web",
    state: "running",
    started_at: ago(26 * 3600_000),
    last_failure: null,
    last_failure_at: null,
    restarts: 0,
    last_line: null,
    last_line_at: null,
  },
  {
    name: "browser",
    state: "down",
    started_at: null,
    last_failure: "could not start: The system cannot find the file specified. (os error 2)",
    last_failure_at: ago(2 * 60_000),
    restarts: 14,
    last_line: null,
    last_line_at: null,
  },
];

/**
 * One quota reading, carrying every visual the notch can draw.
 *
 * `claude` is the vendor's own endpoint, read a minute ago, with one comfortable window and one
 * past the warning threshold; `codex` is the derived kind — computed from files on this machine,
 * so hours old is normal — with a window that has since rolled over and no long window at all.
 * Between them that is all four tones (`ok`, `warn`, `stale`, and the dashed `unmeasured`), both
 * fidelities, and a countdown in days beside one in hours.
 */
const QUOTA: QuotaReport = {
  source: "sidecar",
  cached: false,
  providers: [
    {
      provider: "claude",
      fidelity: "official",
      read_at: ago(MINUTE),
      detail: "",
      severity: "warning",
      windows: [
        {
          window: "7d",
          used_fraction: 0.46,
          resets_at: "2026-08-28T11:00:00Z",
          stale: false,
          state: "ok",
        },
        {
          window: "5h",
          used_fraction: 0.82,
          resets_at: "2026-08-24T11:00:00Z",
          stale: false,
          state: "warn",
        },
      ],
    },
    {
      provider: "codex",
      fidelity: "derived",
      read_at: ago(3 * HOUR),
      detail: "",
      severity: "",
      windows: [
        {
          window: "5h",
          used_fraction: 0.97,
          resets_at: "2026-08-24T06:00:00Z",
          stale: true,
          state: "stale",
        },
      ],
    },
  ],
};

/** The files root by folder path, as `GET /files?path=` lists it. */
const FILES: Record<string, { name: string; is_dir: boolean; size_bytes: number; modified: string | null }[]> = {
  "": [
    { name: "invoices", is_dir: true, size_bytes: 0, modified: ago(2 * DAY) },
    { name: "mail-filing", is_dir: true, size_bytes: 0, modified: ago(3 * HOUR) },
    { name: "scans", is_dir: true, size_bytes: 0, modified: ago(9 * DAY) },
    { name: "team-alpha", is_dir: true, size_bytes: 0, modified: ago(DAY) },
    { name: "notes.md", is_dir: false, size_bytes: 4_812, modified: ago(40 * MINUTE) },
    {
      name: "2026-09-18-quarterly-supplier-reconciliation-with-all-attachments-merged-final-v3.pdf",
      is_dir: false,
      size_bytes: 3_418_902,
      modified: ago(6 * DAY),
    },
    { name: "roster-export.csv", is_dir: false, size_bytes: 91_220, modified: null },
  ],
  invoices: [
    { name: "2026", is_dir: true, size_bytes: 0, modified: ago(2 * DAY) },
    { name: "INV-20417.pdf", is_dir: false, size_bytes: 211_004, modified: ago(2 * DAY) },
  ],
  "mail-filing": [{ name: "from-accountant", is_dir: true, size_bytes: 0, modified: ago(3 * HOUR) }],
};


/**
 * The knowledge store: what the Brain's queue waits on, and what the Memory
 * section of the Senior Auditor's editor and of Finance's Charter shows.
 */
function scopedKnown(row: Partial<Known> & Pick<Known, "id" | "scope_kind" | "scope_id" | "title" | "body" | "status">): Known {
  return {
    layer: "semantic", source: "run", generator: null, kind: "memory", proposal_id: null,
    supersedes: null, origin_run_id: null, evidence: null, observations: null, fingerprint: null,
    expires_after_runs: null, last_confirmed_at: null, shown_count: 0, outcome_count: 0,
    green_count: 0, last_shown_at: null, created_at: ago(3 * DAY), activated_at: null,
    ended_at: null, ...row,
  };
}

const SCOPED_KNOWLEDGE: Known[] = [
  scopedKnown({ id: 11, scope_kind: "agent", scope_id: "auditor", status: "active", activated_at: ago(6 * DAY),
    title: "Reconcile against the bank export, not the ledger", body: "The ledger lags a day; the bank export is the second source that settles a disagreement.", shown_count: 14, outcome_count: 9, green_count: 8 }),
  scopedKnown({ id: 12, scope_kind: "agent", scope_id: "auditor", status: "active", activated_at: ago(2 * DAY), layer: "procedural", kind: "skill",
    title: "Quote the line that does not add up", body: "A finding names the row and the two numbers; a summary without them gets sent back.", shown_count: 5, outcome_count: 3, green_count: 3 }),
  scopedKnown({ id: 13, scope_kind: "agent", scope_id: "auditor", status: "proposed", proposal_id: 903,
    title: "VAT returns close on the 20th", body: "Seen in three runs: the draft is rejected after the 20th of the following month." }),
  scopedKnown({ id: 14, scope_kind: "team", scope_id: "financas", status: "active", activated_at: ago(9 * DAY),
    title: "Invoices above 5 000 EUR need a second signature", body: "The charter's own rule, learned from a refused payment in March.", shown_count: 21, outcome_count: 12, green_count: 11 }),
  scopedKnown({ id: 15, scope_kind: "team", scope_id: "financas", status: "active", activated_at: ago(1 * DAY), layer: "episodic",
    title: "The supplier portal is down on Sunday nights", body: "Runs scheduled then fail on login; move them to Monday morning.", shown_count: 2, outcome_count: 1, green_count: 1 }),
  scopedKnown({ id: 16, scope_kind: "project", scope_id: "nucleos", status: "proposed", proposal_id: 901, source: "distiller", generator: "refine",
    title: "Run http.rs tests in the bin target", body: "`cargo test --lib` never reaches them; `--bin nucleos-core` does." }),
  scopedKnown({ id: 17, scope_kind: "machine", scope_id: null, status: "proposed", proposal_id: 902, source: "consolidator",
    title: "Git's bash is the POSIX shell here", body: "`bash` on PATH is WSL; name Git's bash.exe explicitly." }),
];

/** What the agent page's loadout preview photographs: memory, one approved extra, one missing ref. */
const LOADOUT_PREVIEW = {
  agent_id: "copywriter",
  team_id: null,
  box: "job_node",
  memory: "What you know:\n- Copy is short: one idea per sentence.",
  block: [
    "What you know:",
    "- Copy is short: one idea per sentence.",
    "",
    "Context files you were given (open one with the read_context tool):",
    "- C:/brand/voice.md (file) — the house voice",
    "- C:/brand/old-launch.md (file) (em falta)",
  ].join("\n"),
  tools: [{ name: "read_context", origin: "base" }, { name: "request_tool", origin: "base" }, { name: "web_read", origin: "agent" }],
  refs: [
    { owner_kind: "agent", path: "C:/brand/voice.md", kind: "file", note: "the house voice", state: "active" },
    { owner_kind: "agent", path: "C:/brand/old-launch.md", kind: "file", note: null, state: "missing" },
  ],
  add_dirs: [],
};

export const KNOWLEDGE: Known[] = [...PROJECT_KNOWLEDGE, ...SCOPED_KNOWLEDGE];

function areaRow(over: Partial<AreaRowView> & Pick<AreaRowView, "id" | "title" | "body">): AreaRowView {
  return {
    trial: false,
    source: "study",
    evidence: null,
    trial_started_at: null,
    shown_count: 0,
    outcome_count: 0,
    green_count: 0,
    exam: null,
    ...over,
  };
}

export const AREA_LIST: AreaSummary[] = [
  { slug: "coding", display_name: "Coding", permanent: 3, trial: 2, agents: 1, study_in_flight: false, last_study_at: ago(2 * DAY) },
  { slug: "review", display_name: "Review", permanent: 2, trial: 1, agents: 1, study_in_flight: true, last_study_at: ago(5 * DAY) },
  { slug: "research", display_name: "Research", permanent: 1, trial: 0, agents: 1, study_in_flight: false, last_study_at: null },
];

export const AREA_VIEWS: Record<string, AreaView> = {
  coding: {
    slug: "coding",
    display_name: "Coding",
    study_in_flight: false,
    last_study_at: ago(2 * DAY),
    rows: [
      areaRow({
        id: 9101,
        title: "Run the narrowest test first",
        body: "Start with the single failing test before the suite.",
        trial: true,
        trial_started_at: ago(3 * DAY),
        shown_count: 6,
        outcome_count: 4,
        green_count: 3,
        exam: { rounds: 1, gain: 0.4 },
      }),
      areaRow({
        id: 9102,
        title: "Read the caller before changing a signature",
        body: "List every caller first, then edit.",
        trial: true,
        trial_started_at: ago(1 * DAY),
        shown_count: 1,
        exam: { rounds: 0, gain: null },
      }),
      areaRow({
        id: 9103,
        title: "Keep a diff small",
        body: "One concern per commit.",
        source: "seed",
        shown_count: 40,
        outcome_count: 31,
        green_count: 27,
      }),
      areaRow({
        id: 9104,
        title: "Name the failing assertion in the commit",
        body: "State which check was red and why.",
        source: "distiller",
        evidence: JSON.stringify([{ t: "run", id: 812 }]),
        shown_count: 18,
        outcome_count: 12,
        green_count: 10,
      }),
      areaRow({
        id: 9105,
        title: "Prefer a typed builder to a literal",
        body: "A builder fails the build when the type drifts.",
        shown_count: 22,
        outcome_count: 15,
        green_count: 12,
      }),
    ],
  },
  review: {
    slug: "review",
    display_name: "Review",
    study_in_flight: true,
    last_study_at: ago(5 * DAY),
    rows: [
      areaRow({ id: 9201, title: "Check the boundary, not the middle", body: "Edge values catch most defects.", trial: true, trial_started_at: ago(2 * DAY), exam: { rounds: 0, gain: null } }),
      areaRow({ id: 9202, title: "Ask for the failing case", body: "A claim of a bug comes with a reproduction.", shown_count: 9 }),
      areaRow({ id: 9203, title: "Read the test before the code", body: "The test states the intent.", source: "seed", shown_count: 12 }),
    ],
  },
  research: {
    slug: "research",
    display_name: "Research",
    study_in_flight: false,
    last_study_at: null,
    rows: [areaRow({ id: 9301, title: "Cite the source", body: "Every figure names where it came from.", source: "seed" })],
  },
};

/*
  The themes the Brain groups notes and knowledge under: two accepted (one carrying its synthesis,
  as the núcleo shows it only for an accepted theme), two proposed and waiting for a decision.
*/
const theme = (
  id: number,
  name: string,
  state: ThemeState,
  synthesis: string | null,
  members: ThemeMember[],
): ThemeDetail => ({
  id,
  name,
  state,
  merged_into: null,
  synthesis,
  created_at: "2026-10-20T09:00:00Z",
  decided_at: state === "accepted" ? "2026-10-21T10:30:00Z" : null,
  members,
});

const member = (kind: string, id: number, label: string, origin = "distiller"): ThemeMember => ({
  kind,
  id,
  origin,
  excluded: false,
  label,
  missing: false,
});

export const THEMES: ThemeDetail[] = [
  theme(
    1,
    "Release discipline",
    "accepted",
    "Releases ship from a green master only; every hotfix is merged back the same day.",
    [member("note", 1, "Release checklist", "owner"), member("knowledge", 1, "Tag after the gates pass")],
  ),
  theme(2, "Writing voice", "accepted", null, [
    member("note", 2, "House voice", "owner"),
    member("knowledge", 2, "Short sentences, no hedging"),
  ]),
  theme(3, "Build cost", "proposed", null, [
    member("note", 3, "Cargo target pools"),
    member("knowledge", 3, "Heavy commands go through the broker"),
  ]),
  theme(4, "Inbox triage", "proposed", null, [member("note", 4, "Weekly mail sweep")]),
];

/** The list shape: the detail without its members and synthesis, with the live member count. */
const themeRow = (t: ThemeDetail): ThemeRow => ({
  id: t.id,
  name: t.name,
  state: t.state,
  merged_into: t.merged_into,
  members: t.members.filter((m) => !m.excluded).length,
  created_at: t.created_at,
});

/**
 * The tools beyond the base: what the Tools section of the Senior Auditor's editor and of
 * Finance's Charter shows, and what the Brain's "Tools to approve" waits on.
 */
const LOADOUT_TOOLS: LoadoutTool[] = [
  { id: 1, owner_kind: "agent", owner_id: "auditor", tool: "web_read", status: "active", source: "request",
    reason: "The supplier's VAT notice is a web page, not a file.", run_id: "412", created_at: ago(5 * DAY), decided_at: ago(4 * DAY) },
  { id: 2, owner_kind: "team", owner_id: "financas", tool: "web_search", status: "active", source: "owner",
    reason: null, run_id: null, created_at: ago(8 * DAY), decided_at: ago(8 * DAY) },
  { id: 3, owner_kind: "agent", owner_id: "auditor", tool: "email_queue", status: "proposed", source: "request",
    reason: "The finding has to reach the supplier before the 20th.", run_id: "431", created_at: ago(2 * HOUR), decided_at: null },
];

/*
  The operation room (/operation): the ops snapshot, the heavy broker, and four trees with their
  jobs and work nodes, so the root, Build, a tree's metro, a branch and the Machine all draw.
*/
const opsItem = (id: string, kind: string, state: string, ageMin: number, label: string, extra: object = {}) => ({
  id, kind, state, age_s: ageMin * 60, label, ...extra,
});
export const OPS_SNAPSHOT = {
  seq: 1053,
  stages: [
    { stage: "request", count: 2, oldest_age_s: 55 * 60, items: [
      opsItem("p7", "proposal", "queued", 55, "Show spend per tree"),
      opsItem("p8", "proposal", "queued", 12, "Retry a failed sidecar"),
    ] },
    { stage: "work", count: 4, oldest_age_s: 190 * 60, items: [
      opsItem("t-login", "tree", "running", 190, "Fix login"),
      opsItem("t-ledger", "tree", "running", 75, "Ledger export"),
      opsItem("t-docs", "tree", "held", 40, "Tidy docs"),
      opsItem("21", "run", "running", 6, "api: token refresh"),
    ] },
    { stage: "gate", count: 5, oldest_age_s: 25 * 60, items: [
      opsItem("v31", "verify", "running", 4, "verify api"),
      opsItem("v32", "verify", "running", 2, "verify export"),
      opsItem("v33", "verify", "queued", 9, "verify ui", { priority: 1 }),
      opsItem("v34", "verify", "queued", 14, "verify docs", { priority: 2 }),
      opsItem("v35", "verify", "queued", 25, "verify cache", { priority: 3 }),
    ] },
    { stage: "merge", count: 3, oldest_age_s: 18 * 60, items: [
      opsItem("m9", "vcs", "running", 3, "merge api"),
      opsItem("m10", "vcs", "queued", 11, "merge export"),
      opsItem("m11", "vcs", "queued", 18, "merge ui"),
    ] },
    { stage: "master", count: 1, items: [opsItem("master", "master", "green", 30, "master")] },
    { stage: "waiting", count: 1, oldest_age_s: 17 * 60 * 60, items: [
      opsItem("d1", "decision", "awaiting owner", 17 * 60, "api left its paths: widen them?"),
    ] },
  ],
};
/** The ledger behind the room: the newest transitions, oldest first, ending at the snapshot's seq. */
export const opsLiveRows = (now: number) =>
  [
    ["tree", "t-login", "request", "work", "branch area opened", null, 540],
    ["vcs", "m8", "gate", "merge", "merge ui", "run-19", 300],
    ["run", "20", "work", "gate", "verify export queued", "run-20", 255],
    ["verify", "v32", "work", "gate", "gate started", "run-20", 210],
    ["vcs", "m8", "merge", "master", "merged to master", "run-19", 170],
    ["verify", "v31", "gate", "work", "api red: 3 tests", "run-21", 120],
    ["run", "21", "gate", "work", "ladder: catch-up, fix attempt 1", "run-21", 95],
    ["proposal", "p8", "request", "request", "queued by owner", null, 70],
    ["decision", "d1", "work", "waiting", "api left its paths", "run-21", 45],
    ["tree", "t-login", "work", "waiting", "branch api parked on a fence", null, 30],
    ["vcs", "m9", "gate", "merge", "merge api", "run-22", 12],
  ].map(([entity_kind, id, from, to, cause, run_id, ago], i) => ({
    seq: 1044 + i,
    entity_kind,
    id,
    from,
    to,
    cause,
    run_id,
    at: new Date(now - (ago as number) * 1000).toISOString(),
  }));
const OPS_HEAVY = {
  capacity: 4,
  slots: { total: 4, free: 1 },
  queue: 3,
  locks: [
    { hash: "a1f3", worktree: "C:/nucleos-dev/wt/api", acquired: 1_760_000_000, alive: true },
    { hash: "b772", worktree: "C:/nucleos-dev/wt/export", acquired: 1_760_000_300, alive: true },
    { hash: "c0d1", worktree: "C:/nucleos-dev/wt/ui", acquired: 1_760_000_600, alive: true },
  ],
};
const stamp = (ms: number) => new Date(Date.now() - ms).toISOString();
const treeJob = (id: string, root: string, project: string | null, branches: object, extra: object = {}) => ({
  id, root_node_id: root, project_id: project, feature_branch: `spec/${id}`, state: "running",
  created_at: stamp(4 * HOUR), waiting_after: null, manifest: { branches }, pending_starts: [], open_decisions: [], ...extra,
});
const TREE_JOBS: Record<string, unknown> = {
  "t-login": treeJob("t-login", "r1", "nucleos", {
    area: { name: "area", state: "open", node_id: "o1" },
    api: { name: "api", state: "parked", node_id: "n-api", parent: "area",
      park: { decision_id: "d1", question: "api left its paths: widen them?" },
      gates: [{ at: stamp(70 * MINUTE), verdict: "red", failed_tests: ["token::refresh", "token::expiry"] }],
      fix_attempts: [{ at: stamp(55 * MINUTE), k: 1, cap: 3 }] },
    ui: { name: "ui", state: "merged", node_id: "n-ui", parent: "area", merged_at: stamp(50 * MINUTE),
      gates: [{ at: stamp(80 * MINUTE), verdict: "green" }] },
    docs: { name: "docs", state: "gating", node_id: "n-docs", parent: "area", gates: [] },
  }, {
    pending_starts: [{ name: "e2e", since: stamp(20 * MINUTE), reason: "after api" }],
    open_decisions: [{ id: "d1", branch: "api", node_id: "n-api", question: "api left its paths: widen them?", created_at: stamp(17 * HOUR) }],
  }),
  "t-ledger": treeJob("t-ledger", "r2", "nucleos", {
    export: { name: "export", state: "fixing", node_id: "n-exp", parent: null,
      gates: [{ at: stamp(30 * MINUTE), verdict: "red", failed_tests: ["csv::quote"] }],
      fix_attempts: [{ at: stamp(22 * MINUTE), k: 1, cap: 3 }] },
    schema: { name: "schema", state: "done", node_id: "n-sch", parent: null, merged_at: stamp(45 * MINUTE) },
  }),
  "t-docs": treeJob("t-docs", "r3", null, {
    pages: { name: "pages", state: "queued", node_id: "n-pg", parent: null },
  }, { waiting_after: { tree: "t-login", reason: "same files" } }),
  "t-old": treeJob("t-old", "r4", "nucleos", {}, { state: "finished" }),
};
const wnode = (id: string, parent: string | null, depth: number, kind: string, title: string, status: string, ageMin: number) => ({
  id, parent_id: parent, depth, kind, title, status, created_at: stamp(ageMin * MINUTE), updated_at: stamp(Math.max(1, ageMin / 4) * MINUTE),
});
const NODE_TREES: Record<string, unknown> = {
  r1: { root_id: "r1", nodes: [
    wnode("r1", null, 0, "root", "Fix login", "active", 190),
    wnode("o1", "r1", 1, "orchestrator", "area", "active", 185),
    wnode("n-api", "o1", 2, "leaf", "api", "active", 120),
    wnode("n-ui", "o1", 2, "leaf", "ui", "done", 110),
    wnode("n-docs", "o1", 2, "leaf", "docs", "active", 40),
  ] },
  r2: { root_id: "r2", nodes: [
    wnode("r2", null, 0, "root", "Ledger export", "active", 75),
    wnode("n-exp", "r2", 1, "leaf", "export", "active", 60),
    wnode("n-sch", "r2", 1, "leaf", "schema", "done", 70),
  ] },
  r3: { root_id: "r3", nodes: [wnode("r3", null, 0, "root", "Tidy docs", "active", 40), wnode("n-pg", "r3", 1, "leaf", "pages", "queued", 38)] },
};
const treeRow = (id: string, title: string, state: string, ageMin: number, waiting: object | null, branches: string[]) => ({
  id, title, has_title: true, purpose: null, state, created_at: stamp(ageMin * MINUTE), waiting,
  cost: { runs: branches.length * 3, usd: branches.length * 1.35, unmeasured_runs: 0 },
  branches: branches.map((name) => ({ name, state: null, node_id: null, purpose: null, what_it_did: null, what_changes_for_you: null, journal: [], gates: [] })),
});
const TREE_ROWS = [
  treeRow("t-login", "Fix login", "running", 190, {
    since: stamp(17 * HOUR), wait_secs: 61_200, wait_human: "17h", why: "Branch api changed files outside its declared paths [src/api/**]: src/pages/Waiting.tsx, src/ui/Tip.tsx. Move that change to the branch that owns those paths, or widen the fence.",
    decision_id: "d1", branch: "api", what_to_do: "Answer: api left its paths",
  }, ["area", "api", "ui", "docs"]),
  treeRow("t-ledger", "Ledger export", "running", 75, null, ["export", "schema"]),
  treeRow("t-docs", "Tidy docs", "queued", 40, null, ["pages"]),
  treeRow("t-old", "Old cleanup", "finished", 3000, null, []),
];

export function answer(path: string, init?: RequestInit): unknown {
  /*
    The house's capacity, with nobody holding a slot. It is here so the Codigo
    mode can be photographed at all: it reads `concurrency.data?.projects` and
    then calls `.find` on it unguarded, so the empty-list default this file
    gives everything else was a crash rather than an empty screen — and the
    empty screen is exactly the one worth looking at, because the door into the
    inspector is drawn in it.
  */
  if (path === "/ops/snapshot") return OPS_SNAPSHOT;
  if (path === "/ops/heavy") return OPS_HEAVY;
  if (path === "/journal/trees") return { trees: TREE_ROWS };
  const treeRoute = /^\/trees\/([^/?]+)(\/journal)?$/.exec(path);
  if (treeRoute !== null && init?.method === undefined) {
    return treeRoute[2] === undefined ? (TREE_JOBS[treeRoute[1]] ?? null) : { entries: [] };
  }
  const nodeRoute = /^\/nodes\/tree\/([^/?]+)/.exec(path);
  if (nodeRoute !== null) return NODE_TREES[nodeRoute[1]] ?? { root_id: nodeRoute[1], nodes: [] };

  if (path === "/concurrency") {
    return {
      house: { limit: 4, held: 1 },
      projects: [
        {
          project_id: "alpha",
          limit: 4,
          slots: [
            {
              project_id: "alpha",
              slot: 0,
              owner_kind: "job",
              owner_id: JOB.id,
              claimed_at: ago(DAY / 12),
              job_id: null,
              ordinal: null,
              item_status: null,
              wave_id: null,
              lease_renewed_at: null,
            },
          ],
          collision: {
            declared: { state: "clean", overlaps: [] },
            observed: { state: "not_measured", overlaps: [] },
          },
        },
      ],
    } satisfies Concurrency;
  }

  // The account pool (System > Accounts): a subscription near its 5h ceiling, an API key that is
  // paused, and a Codex login that expired, so every state badge and meter has a row to land on.
  if (path === "/accounts" && init?.method === undefined) {
    const window = (name: string, used: number | null, resetsInMs: number | null, stale = false) => ({
      name,
      used_fraction: used,
      resets_at: resetsInMs === null ? null : new Date(NOW + resetsInMs).toISOString(),
      stale,
    });
    return {
      engines: ["claude", "codex"],
      accounts: [
        {
          id: "claude:work", engine: "claude", provider: "anthropic", label: "work", kind: "subscription",
          state: "active", is_default: true, created_at: ago(40 * DAY), updated_at: ago(2 * MINUTE), live_sessions: 3,
          usage: { source: "oauth", read_at: ago(2 * MINUTE), windows: [window("5h", 0.82, 70 * MINUTE), window("7d", 0.46, 3 * DAY)] },
        },
        {
          id: "claude:api", engine: "claude", provider: "anthropic", label: "api-overflow", kind: "api_key",
          state: "paused", is_default: false, created_at: ago(18 * DAY), updated_at: ago(2 * DAY), live_sessions: 0,
          usage: null,
        },
        {
          id: "codex:personal", engine: "codex", provider: "openai", label: "personal", kind: "subscription",
          state: "needs_login", is_default: false, created_at: ago(25 * DAY), updated_at: ago(6 * HOUR), live_sessions: 0,
          usage: { source: "cli", read_at: ago(6 * HOUR), windows: [window("5h", 0.12, null, true), window("7d", null, null, true)] },
        },
      ],
    } satisfies AccountsResponse;
  }
  if (path === "/account-pool/default") return { choice: "auto" };

  if (path === "/jobs" || path.startsWith("/jobs?")) return [JOB];
  if (/^\/jobs\/\d+$/.test(path)) return JOB_VIEW;
  if (path === "/route/report" || path.startsWith("/route/report?")) return ROUTE_REPORT;
  // The OS sandbox has no backend yet, which is what the real daemon answers today.
  if (path === "/sandbox/status") return { state: "no_backend", banner: "sandbox por implementar" };
  if (/^\/runs\/\d+\/stop$/.test(path)) return RUN_STOP;
  if (/^\/runs\/2\/tail\?since=0$/.test(path)) {
    return { text: LIVE_TAIL_TEXT, next: LIVE_TAIL_TEXT.length, live: true } satisfies RunTailChunk;
  }
  if (/^\/runs\/2\/tail/.test(path)) return { text: "", next: LIVE_TAIL_TEXT.length, live: true } satisfies RunTailChunk;
  if (/^\/runs\/\d+\/tail/.test(path)) return RUN_TAIL;
  if ((path === "/runs" || path.startsWith("/runs?")) && init?.method === undefined) {
    const [, query] = splitQuery(path);
    let runs = liveRuns(RUN_INDEX, currentRunsStep());
    if (query.get("live") === "true") {
      runs = runs.filter((run) => ["running", "awaiting_approval"].includes(run.status));
    }
    for (const key of ["status", "project_id", "mode"] as const) {
      const value = query.get(key);
      if (value !== null) runs = runs.filter((run) => run[key] === value);
    }
    const q = query.get("q");
    if (q !== null) runs = runs.filter((run) => run.prompt_excerpt.toLowerCase().includes(q.toLowerCase()));
    const rawLimit = query.get("limit");
    const limit = rawLimit === null ? Number.NaN : Number(rawLimit);
    return Number.isFinite(limit) ? runs.slice(0, limit) : runs;
  }
  if (path === "/runs/2" && init?.method === undefined) return LIVE_RUN_DETAIL;
  if (/^\/runs\/\d+$/.test(path) && init?.method === undefined) return RUN_DETAIL;
  if (/^\/email\/\d+$/.test(path) && init?.method === undefined) return EMAIL_DETAIL;
  if (path === "/email/queue" || path.startsWith("/email/queue?")) {
    const q = splitQuery(path)[1].get("q")?.toLowerCase();
    if (q === undefined) return MAIL_QUEUE;
    return MAIL_QUEUE.filter((row) =>
      [row.from_name, row.from_addr, row.subject, row.triage_summary].some((text) => text?.toLowerCase().includes(q)),
    );
  }
  if (path === "/config/email") {
    // The one fixture that answers differently by URL: a disarmed pillar is a state the queue
    // itself cannot show — mail keeps arriving either way — so the shot that proves the header
    // says it needs the page asked for under `?disarmed`.
    const disarmed = typeof location !== "undefined" && location.search.includes("disarmed");
    return disarmed ? { ...EMAIL_CONFIG, armed: false } : EMAIL_CONFIG;
  }
  if (path.startsWith("/email/cursor?")) return { uidvalidity: 1_694_512_331, last_uid: 48_213 };

  if (path === "/projects") return PROJECTS;

  /*
    "Add a project"'s reading of a folder. Without it the path fell through to a route that answered
    something else, and the wizard threw on the missing `root` the moment anybody pressed "look".
    Any folder is a git repository with a pipeline and three commands, so steps two and three have
    something to show; the root is the folder asked about, as the núcleo resolves it.
  */
  if (path.startsWith("/projects/detect?")) {
    const root = (splitQuery(path)[1].get("path") ?? "").replace(/\\/g, "/").replace(/\/+$/, "");
    const detected: Detected = {
      root,
      is_git: true,
      remote: "git@github.com:owner/" + (root.split("/").pop() ?? "project") + ".git",
      branch: "main",
      head: "4f2a9c1",
      harnesses: [{ path: ".ai", what: "a written-down pipeline", files: 42 }],
      commands: [
        { name: "test", command: "npm test", source: "package.json" },
        { name: "lint", command: "npm run lint", source: "package.json" },
        { name: "build", command: "npm run build", source: "package.json" },
      ],
      commands_omitted: 0,
      gate: { command: "npm test", source: "package.json" },
      taken_by: null,
    };
    return detected;
  }

  /*
    The files root, filled — every other page's shots had content and this one only ever had
    its empty state, which hides the table, the tree, long names and the selection bar. `?empty`
    keeps that state photographable. `scans` is the folder `refusal` below turns into a 500, so
    the tree's unread mark is in the shot rather than only in a test.
  */
  if (path.startsWith("/files?")) {
    const empty = typeof location !== "undefined" && location.search.includes("empty");
    return empty ? [] : (FILES[splitQuery(path)[1].get("path") ?? ""] ?? []);
  }
  // Two entries in the trash, a file and a folder, so the Recently deleted
  // fold has rows to draw when a shot opens it.
  if (path === "/files/trash") {
    return [
      {
        id: "20260924T090500123-a1",
        path: "invoices/2026-08-draft.pdf",
        is_dir: false,
        size_bytes: 88_210,
        deleted_at: "2026-09-24T09:05:00Z",
      },
      {
        id: "20260921T171200004-b7",
        path: "old-exports",
        is_dir: true,
        size_bytes: 0,
        deleted_at: "2026-09-21T17:12:00Z",
      },
    ];
  }

  /*
    The inspector's readers, which are the only routes here that carry a query
    string — so the path is split before it is matched. `cat` and `diff` are
    NOT here: they come back from the núcleo as a bare `String` and are answered
    by `answerText`, which is the same split `Projects.test.tsx` records.
  */
  const [route, query] = splitQuery(path);
  const inspect = /^\/projects\/([^/]+)\/(rules|ls|grep)$/.exec(route);
  if (inspect !== null) {
    const [, id, reader] = inspect;
    if (reader === "rules") return RULES[id] ?? rules({ project_id: id });
    if (reader === "ls") return TREE[query.get("path") ?? ""] ?? [];
    return query.get("q") === null ? [] : MATCHES;
  }

  /*
    The calendar's three reads. `events` is the only one that carries a window,
    and it is answered by FILTERING rather than by returning the whole fixture:
    the page asks for the six weeks it draws, and a fake that ignored `from`
    and `to` would photograph a March event in the August grid — which is
    precisely the class of defect the DST shot exists to catch.

    Filtered on `starts_at`, and not on `occurrence_local`, because that is
    what `recurrence.rs`'s `expand` does — the fixture's moved occurrence is in
    the answer for the week it was moved TO, and the page is expected to draw
    it there.
  */
  if (route === "/calendar/events") {
    const from = Date.parse(query.get("from") ?? "");
    const to = Date.parse(query.get("to") ?? "");
    if (Number.isNaN(from) || Number.isNaN(to)) return [];
    return [...CALENDAR, ...CALENDAR_DST].filter((occurrence) => {
      const starts = Date.parse(occurrence.starts_at);
      return Date.parse(occurrence.ends_at) > from && starts < to;
    });
  }
  /*
    The whole daemon's health, and the reason the System page could not be
    photographed at all: `headlineFor` reads `readout.subsystems.filter(...)`
    unguarded, so the empty-list default this file gives everything else was a
    crash — `Cannot read properties of undefined (reading 'length')` — and the
    page came back as the router's apology instead of a page. Same failure as
    `/concurrency` and the State readings above, and the third of its kind.

    In the daemon's own subsystem order (`health.rs:142-183`), never sorted, and
    deliberately not a clean bill: one sidecar is down, one is degraded and two
    are switched off, because `disabled` and `down` are different sentences and
    a preview of ten green rows can photograph neither. The aggregate agrees
    with the rows — `degraded`, not `ok`, because something is.
  */
  if (path === "/health/readout") {
    return {
      status: "degraded",
      subsystems: [
        { name: "sqlite_pool", status: "ok" },
        { name: "cli_binary", status: "ok" },
        { name: "credential_manager", status: "ok" },
        { name: "worktree_disk", status: "degraded", reason: "low-disk-space" },
        { name: "echo_sidecar", status: "ok" },
        { name: "telegram_sidecar", status: "ok" },
        { name: "email_sidecar", status: "ok" },
        { name: "web_sidecar", status: "ok" },
        { name: "browser_sidecar", status: "down", reason: "not-running" },
        { name: "voice_transcriber", status: "disabled", reason: "not-configured" },
      ],
    } satisfies HealthReadout;
  }

  if (path === "/sidecars" && init?.method === undefined) return SIDECARS;
  if (path === "/backups" && init?.method === undefined) return BACKUPS;
  if (path === "/system/storage") return STORAGE;
  // Stateless like every other write here: the panel photographed after a press would otherwise
  // depend on which shots ran before it.
  if (path === "/system/storage/compact" && init?.method === "POST") {
    return { applies: "on next daemon start" };
  }
  if (path === "/pii/observations") return PII;
  if (path === "/api-tokens" && init?.method === undefined) return API_TOKENS;
  // The rest of the Tokens tab: without these the tab threw on a missing Tailscale state.
  if (path === "/remote/setup" && init?.method === undefined) {
    return {
      enabled: true,
      public_origin: "https://studio.tail1234.ts.net",
      tailscale: { installed: true, signed_in: true, dns_name: "studio.tail1234.ts.net", https_ok: true },
      serving: true,
      funnel: false,
      port_taken: false,
    };
  }
  if (path === "/remote/devices" && init?.method === undefined) {
    return [
      { id: 1, name: "Paulo's phone", access_level: "run-creating", created_at: ago(12 * DAY), last_seen_at: ago(2 * HOUR), revoked_at: null, owner: false },
      { id: 2, name: "Laptop (owner)", access_level: "admin", created_at: ago(30 * DAY), last_seen_at: ago(10 * 60_000), revoked_at: null, owner: true },
    ];
  }
  if (path === "/system/autostart" && init?.method === undefined) {
    return { mode: "at-login", at_boot: true, needs_password: true, why_not: null };
  }
  if (path === "/settings") {
    return Object.entries(PREVIEW_SETTINGS).map(([name, doc]) => ({
      scope: "machine",
      name,
      kind: "machine",
      takes_effect: "when the daemon restarts",
      present: true,
      unreadable: false,
      version: doc.version,
    }));
  }
  const settingsDoc = /^\/settings\/machine\/([^/]+)(\/history)?$/.exec(path);
  if (settingsDoc !== null && Object.prototype.hasOwnProperty.call(PREVIEW_SETTINGS, settingsDoc[1])) {
    const doc = PREVIEW_SETTINGS[settingsDoc[1]];
    if (settingsDoc[2] !== undefined) return [];
    if (init?.method === "PUT") {
      const sent = JSON.parse(String(init.body)) as { body: Record<string, unknown> };
      doc.body = sent.body;
      doc.version += 1;
      return { version: doc.version };
    }
    return { body: doc.body, version: doc.version, schema: doc.schema };
  }
  if (path === "/config/machine" && init?.method === undefined) return MACHINE_CONFIG;
  if (path === "/config/distiller" && init?.method === undefined) return { model: "cloud" };
  if (path === "/engines/agy" && init?.method === undefined) {
    return {
      enabled: false,
      acknowledged: false,
      warning: "Preview text: the real warning comes from the daemon when you switch this engine on.",
      warning_version: 1,
      installed: true,
    };
  }
  if (path === "/config/capture" && init?.method === undefined) return { answer_days: 5, digest_hour: 18 };
  if (path === "/capture-digests") return [];
  if (path === "/config/embedding" && init?.method === undefined) return { model: "qwen3-embedding:0.6b" };
  if (path === "/config/local-models") return { installed: ["qwen3:8b", "llama3.2:3b"] };
  if (path === "/config/secrets" && init?.method === undefined) return { secrets: MACHINE_SECRETS };
  if (route === "/notifications/policy") {
    const channel = query.get("channel");
    if (channel === null) {
      if (init?.method === undefined) return NOTIFY_POLICY;
    } else {
      if (init?.method === undefined) return CHANNEL_NOTIFY_POLICY[channel];
      if (init.method === "PUT") return undefined;
    }
  }

  /* Channel management (annex E). Writes are stateless like every other write here. */
  if (route === "/channels" && init?.method === undefined) return CHANNELS;
  if (route === "/channels/primary" && init?.method === "PUT") {
    const body = JSON.parse(init.body as string) as { channel: string | null };
    // Clearing the primary only leaves `no_primary`; it never reseeds.
    return { primary: body.channel, reseeded: body.channel !== null && body.channel !== "telegram" };
  }
  const topicsRoute = /^\/channels\/([^/]+)\/topics(\/[^/]+\/recreate)?$/.exec(route);
  if (topicsRoute !== null) {
    if (topicsRoute[2] !== undefined) return undefined;
    return CHANNEL_TOPICS[decodeURIComponent(topicsRoute[1])] ?? { supported: false, topics_auto: true, topics: [] };
  }
  if (path === "/settings/machine/channels%2Ftelegram") {
    if (init?.method === "PUT") return { version: 2 };
    return { body: { topics_auto: true }, version: 1, schema: { type: "object", properties: { topics_auto: { type: "boolean" } } } };
  }
  const channelRoute = /^\/channels\/([^/]+)\/(pairing|identities)(?:\/([^/]+)(\/home)?)?$/.exec(route);
  if (channelRoute !== null) {
    const id = decodeURIComponent(channelRoute[1]);
    const method = init?.method ?? "GET";
    if (channelRoute[2] === "pairing" && channelRoute[3] === undefined) {
      if (method === "POST") return PAIRING_CODE;
      if (method === "DELETE") return undefined;
      if (method === "GET") return PAIRING_STATUS[id] ?? { state: "none" };
    }
    if (channelRoute[2] === "identities") {
      if (channelRoute[3] === undefined && method === "GET") return CHANNEL_IDENTITIES[id];
      if (channelRoute[3] !== undefined && channelRoute[4] === undefined && method === "DELETE") {
        return { removed: 1, home_cleared: false };
      }
      if (channelRoute[3] !== undefined && channelRoute[4] !== undefined && method === "PUT") {
        const body = JSON.parse(init?.body as string) as { conversation_ref: string };
        return { home: body.conversation_ref, previous: "-100123:5" };
      }
    }
  }
  if (path === "/notifications/kinds") return NOTIFY_KINDS;

  /* The notch's own reading. See `QUOTA` above for why these figures are the shape they are. */
  if (path === "/quota") return QUOTA;

  /*
    Asking a supervisor to try now. Stateless, like every other write in this file, and
    deliberately: flipping `browser` to `running` here would make a shot's answer depend on which
    shots ran before it, and would take the control out of every picture after the first press —
    including the armed one, which is the picture this route exists to make possible.
  */
  const restart = /^\/sidecars\/([^/]+)\/restart$/.exec(path);
  if (restart !== null && init?.method === "POST") {
    return { name: decodeURIComponent(restart[1]), asked: true };
  }

  /*
    What the voice pillar is configured to do, and the second half of the same
    story as `/health/readout` above: the Voice page reads `data.hints.length`
    unguarded, so the empty-list default crashed it — and the crash was hidden
    behind a louder one, because `listen()` from `@tauri-apps/api/event` was
    throwing first until that module got a stub next to `tauri.ts`. Two faults
    in a row on one page is exactly how a preview goes unlooked-at.

    Armed, with a cleanup model, because the interesting picture is the page
    that CAN record: unarmed it draws one sentence and stops. The hints are the
    daemon's own vocabulary list, which is the field that made this necessary.
  */
  if (path === "/voice/config") {
    return {
      armed: true,
      hints: ["NucleOS", "núcleo", "worktree", "autopilot", "sidecar"],
      cleanup_prompt: "Tidy the transcript. Keep the words; drop the ums.",
      cleanup_model: "local/whisper-cleanup",
      retain_dictations_days: 30,
      hotkey: "Ctrl+Shift+D",
      memo_hotkey: "Ctrl+Shift+M",
      conversation_hotkey: "",
      capture_hotkey: "",
      /* Reads but does not speak: the half-configured machine is a real state
         and the one a single `armed` flag would hide. */
      speaks: false,
      max_capture_seconds: 120,
      max_body_bytes: 8 * 1024 * 1024,
    } satisfies VoiceConfigView;
  }

  /*
    Whether the stop is engaged, and the fourth fixture gap of the same shape.

    Unanswered, `kill.data` was `[]`, `[].engaged` was `undefined`, and the rail
    drew "state unread" under the kill switch on every page for ever — which is a
    real state of the app (the first poll has not landed, or that route failed)
    being shown permanently because the preview never answered. It reads as a
    defect in the footer, and the owner reasonably asked why it was there.

    `false` — not engaged — because that is the state the rest of the fixtures
    describe: a núcleo with jobs running and proposals waiting is not a stopped
    one, and a preview that said otherwise would contradict every other page.
  */
  if (path === "/autopilot/kill" && init?.method === undefined) {
    return { engaged: false } satisfies KillSwitchState;
  }

  if (path === "/calendar/busy") return { busy: true };
  if (path === "/calendar/config") return CALENDAR_CONFIG;
  if (path === "/notifications/pending") return HELD;
  if (splitQuery(path)[0] === "/feed") {
    // Narrowed by `q` and cut by `limit` the way the núcleo does, so the palette's global search
    // shows feed lines that match rather than the whole list under every query.
    const params = splitQuery(path)[1];
    const q = (params.get("q") ?? "").trim().toLowerCase();
    const limit = Number(params.get("limit"));
    const lines = q === "" ? FEED : FEED.filter((entry) => entry.summary.toLowerCase().includes(q));
    return Number.isFinite(limit) && limit > 0 ? lines.slice(0, limit) : lines;
  }
  /*
    The axis and its marker. The window and the cursor are applied as the núcleo applies them, so
    the page's incremental poll brings nothing new and a preset photographs exactly its window. A
    POST moves nothing here — a preview is photographed, not used — and answers the marker it was
    given, which is what the page reads back.
  */
  if (splitQuery(path)[0] === "/feed/timeline") {
    const [, query] = splitQuery(path);
    const since = Date.parse(query.get("since") ?? "");
    const until = query.has("until") ? Date.parse(query.get("until") ?? "") : Infinity;
    const after = query.has("after_id") ? Number(query.get("after_id")) : -Infinity;
    const entries = FEED_TIMELINE.filter((row) => {
      const at = Date.parse(row.created_at);
      return at >= since && at <= until && row.id > after;
    });
    return { entries, truncated: false } satisfies FeedTimeline;
  }
  if (path === "/feed/seen") {
    if (init?.method === "POST" && typeof init.body === "string") {
      const { through } = JSON.parse(init.body) as { through: number };
      const line = FEED_TIMELINE.find((row) => row.id === through);
      return { through, through_created_at: line?.created_at ?? null, seen_at: new Date().toISOString() } satisfies FeedSeen;
    }
    return FEED_SEEN;
  }

  /*
    The four readings the State mode leads with — and the reason that mode
    could not be photographed at all. `ModeState` reads
    `readings.data.efficiency.median_total_tokens`, so the empty-list default
    threw before a single control was drawn and the whole page came back as the
    boundary's apology. Same failure as `/concurrency` above, one route along.

    Deliberately not a happy path: some of the runs reported no usage at all,
    the median moved the right way against the window before it, and fifteen
    runs were never judged because nothing asked them to be. Every one of those
    is a sentence this page has to be able to say.
  */
  /*
    What a project would forget by leaving, and what is holding it. Varied per
    project on purpose, because the remove panel says three different things and
    only one of them is reachable from a single fixture: `alpha` has a long
    record and a job holding a slot, so it photographs the refusal; `bravo` has
    a record and nothing in flight, which is the ordinary case with the
    checkbox; `charlie` has nothing at all, and is offered no checkbox because
    there is nothing to decide about.
  */
  const record = /^\/projects\/([^/]+)\/record$/.exec(route);
  if (record !== null) {
    const nothing = { runs: 0, jobs: 0, proposals: 0, decisions: 0, stamps: 0, commands: 0, feed: 0 };
    switch (record[1]) {
      case "alpha":
        return {
          forgets: { ...nothing, runs: 312, jobs: 4, proposals: 3, decisions: 12, stamps: 40, feed: 96 },
          holds: { slots: 1, worktrees: 1 },
        };
      case "bravo":
        return {
          forgets: { ...nothing, runs: 58, proposals: 2, commands: 3 },
          holds: { slots: 0, worktrees: 0 },
        };
      default:
        return { forgets: nothing, holds: { slots: 0, worktrees: 0 } };
    }
  }

  /*
    What deleting a project's folder would take. Four projects, four different
    sentences, because the panel says a different one for each and a single
    fixture would photograph only the dullest: `alpha` has work in flight and
    real uncommitted work, `bravo` is a repository with no remote at all —
    which is the case where nothing in it exists anywhere else — `charlie` was
    never given a folder, and `delta` is a folder git knows nothing about.
  */
  const folder = /^\/projects\/([^/]+)\/folder$/.exec(route);
  if (folder !== null) {
    switch (folder[1]) {
      case "alpha":
        return {
          root: "C:/repos/alpha",
          exists: true,
          only_here: { uncommitted: 12, unpushed: 3 },
          blocked: null,
          holds: { slots: 1, worktrees: 1 },
        };
      case "bravo":
        return {
          root: "C:/repos/bravo-servicos-partilhados",
          exists: true,
          only_here: { uncommitted: 0, unpushed: null },
          blocked: null,
          holds: { slots: 0, worktrees: 0 },
        };
      case "charlie":
        return {
          root: null,
          exists: false,
          only_here: null,
          blocked: {
            refusal: "no_root",
            detail: "this project has no folder recorded, so there is nothing to delete",
          },
          holds: { slots: 0, worktrees: 0 },
        };
      default:
        return {
          root: "C:/repos/delta",
          exists: true,
          only_here: null,
          blocked: null,
          holds: { slots: 0, worktrees: 0 },
        };
    }
  }

  /*
    Analytics (spec analytics-fundacao §6), so the /analytics page and a project's Analytics mode
    can both be photographed with every block populated. The window comes from `?days=` and falls
    back to 30 as the núcleo does.
  */
  const analyticsDaysParam = query.get("days");
  if (route === "/analytics/quota") return previewQuotaHistory(analyticsDaysParam);
  if (route === "/analytics/pipeline") return previewPipeline(null, analyticsDaysParam);
  const projectPipeline = /^\/projects\/([^/]+)\/analytics\/pipeline$/.exec(route);
  if (projectPipeline !== null) {
    return previewPipeline(decodeURIComponent(projectPipeline[1]), analyticsDaysParam);
  }
  if (route === "/analytics/devtime/actions") return previewActionPairs();
  if (route === "/analytics/devtime/actions/shadow") return previewShadowPage(query.get("action"), query.get("rule"));
  if (route === "/analytics/devtime") return previewDevtime(null, analyticsDaysParam);
  const projectDevtime = /^\/projects\/([^/]+)\/analytics\/devtime$/.exec(route);
  if (projectDevtime !== null) {
    return previewDevtime(decodeURIComponent(projectDevtime[1]), analyticsDaysParam);
  }
  if (route === "/analytics") return previewAnalytics(null, analyticsDaysParam);
  const projectAnalytics = /^\/projects\/([^/]+)\/analytics$/.exec(route);
  if (projectAnalytics !== null) {
    return previewAnalytics(decodeURIComponent(projectAnalytics[1]), analyticsDaysParam);
  }

  const readings = /^\/projects\/([^/]+)\/readings$/.exec(route);
  if (readings !== null) {
    return {
      window_days: 30,
      efficiency: {
        measured_runs: 41,
        unmeasured_runs: 6,
        median_total_tokens: 128_400,
        previous_median_total_tokens: 154_900,
      },
      cost: { usd: 13.16, runs: 41 },
      gate: { passed: 22, failed: 3, errored: 1, no_gate: 15 },
      delivered: { landed: 9, timed: 7, median_minutes: 34 },
    } satisfies ProjectReadings;
  }

  /*
    The test map, absent, with something proposed. An object and not a list, so
    the empty default drew State as a crash: `TestsMap` reads `proposal.sources`.
  */
  const testsMap = /^\/projects\/([^/]+)\/tests-map$/.exec(route);
  if (testsMap !== null && init?.method === undefined) {
    return {
      state: "absent",
      errors: [],
      groups: [],
      proposal: {
        yaml: "groups:\n  core:\n    paths: [core/]\n    run: cargo test -p nucleos-core\n",
        sources: ["Cargo.toml", "shell/package.json"],
      },
    } satisfies TestsMapView;
  }

  /*
    The Authority mode's reads. Two are objects -- the remote and where work lands --
    and the empty-list default drew the whole mode as a crash on `targets.length`.
    `alpha` has one shell rule each way and two declared operations, so every table
    photographs with a row in it.
  */
  if (/^\/projects\/([^/]+)\/github-repo$/.test(route)) {
    return { state: "known", repo: "dudas/alpha", remote: "git@github.com:dudas/alpha.git" } satisfies ProjectRepo;
  }
  if (/^\/projects\/([^/]+)\/land-targets$/.test(route) && init?.method === undefined) {
    return { integration: { state: "declared", branch: "master" }, targets: ["release"] } satisfies Landing;
  }
  if (/^\/projects\/([^/]+)\/shell-rules$/.test(route) && init?.method === undefined) {
    return [
      { prefix: "cargo test", tool: null, verdict: "allow", note: "the gate runs it", created_at: ago(5 * DAY).replace("T", " ").slice(0, 19) },
      { prefix: "git push --force", tool: null, verdict: "deny", note: null, created_at: ago(5 * DAY).replace("T", " ").slice(0, 19) },
    ] satisfies ShellRule[];
  }
  if (/^\/projects\/([^/]+)\/github-ops$/.test(route) && init?.method === undefined) return ["pr_create"];
  if (/^\/projects\/([^/]+)\/git-ops$/.test(route) && init?.method === undefined) return ["push"];
  /* The two listings the Authority mode reads, as `gh` prints them: tab-separated rows. */
  if (route === "/github/requests" && init?.method === "POST") {
    const op = (JSON.parse(String(init.body ?? "{}")) as { op?: { op?: string } }).op?.op;
    const stdout =
      op === "run_list"
        ? "completed\tsuccess\tgates\tmaster\ncompleted\tfailure\tgates\tfeat/command-reader\n"
        : "12\tfeat: command reader\tfeat/command-reader\tOPEN\n";
    return { status: "ran", operation: op ?? "pr_list", exit_code: 0, stdout, output_tail: "" } satisfies ReadOutcome;
  }
  if (route === "/github/declarable-ops") {
    return [
      { kind: "pr_list", half: "read", declarable: false },
      { kind: "run_list", half: "read", declarable: false },
      { kind: "pr_create", half: "action", declarable: true },
      { kind: "pr_merge", half: "action", declarable: true },
    ] satisfies DeclarableOp[];
  }
  if (route === "/vcs/declarable-ops") {
    return [
      { kind: "push", declarable: true },
      { kind: "branch-delete", declarable: true },
    ] satisfies DeclarableGitOp[];
  }

  /*
    Where work lands, and what is standing beside it. An object and not a list,
    which is why the empty default could not stand in for it: the panel reads
    `.branches.length` and an array has no such field.

    One branch is `measured: false` on purpose. That is the case the type's own
    comment exists for -- nobody knows how far ahead it is -- and it is drawn
    differently from `0/0`, so a preview without one photographs a panel that
    has never been asked the question.
  */
  const branches = /^\/projects\/([^/]+)\/branches$/.exec(route);
  if (branches !== null) {
    return {
      integration: "master",
      branches: [
        {
          name: "master",
          ahead: 0,
          behind: 0,
          measured: true,
          last_commit_at: ago(2 * 3_600_000),
          last_subject: "merge feat/project-inspector into master",
        },
        {
          name: "feat/command-reader",
          ahead: 7,
          behind: 15,
          measured: true,
          last_commit_at: ago(DAY),
          last_subject: "three limits that pace autonomy nobody asked for",
        },
        {
          name: "tmp/daemon-timeout",
          ahead: 0,
          behind: 0,
          measured: false,
          last_commit_at: ago(9 * DAY),
          last_subject: "a deadline that outlives the gate it guards",
        },
      ],
      omitted: 0,
    } satisfies Branches;
  }

  /*
    The documents the map can be asked to read. Real slugs from this repository,
    long ones included: the picker truncates, and a fixture of short invented
    names would photograph a box that never has to.
  */
  if (/^\/projects\/[^/]+\/map\/specs$/.test(route)) return SPECS;
  if (/^\/projects\/[^/]+\/map$/.test(route)) return MAP;
  /* An object with a list inside it, so the empty-list default cannot stand in. */
  if (/^\/projects\/[^/]+\/map\/silenced$/.test(route)) return { rows: [], total: 0 };

  if (splitQuery(path)[0] === "/assistant/search") {
    // What was said, found by the conversations' own titles here: the preview keeps no transcripts.
    const q = (splitQuery(path)[1].get("q") ?? "").trim().toLowerCase();
    if (q === "") return [];
    return CHATS.filter((chat) => (chat.title ?? "").toLowerCase().includes(q)).map((chat, at) => ({
      chat_id: chat.chat_id,
      title: chat.title,
      turn_id: at + 1,
      side: "answered",
      excerpt: `…${chat.title ?? ""}…`,
      created_at: chat.created_at,
    }));
  }
  if (path === "/assistant/chats") return CHATS;
  if (splitQuery(path)[0] === "/assistant/models") return CHAT_MODELS;
  if (path === "/assistant/ide-sessions") return [];
  /* The project block, and the permission rung with it. `tools: true` so the menu photographs with
     all five reachable -- see the note on `CHATS`. */
  if (path === `/assistant/chats/${CHAT_ID}/project`) {
    return {
      cwd: "C:/Projects/nucleos",
      tools: true,
      session: "s-preview",
      permission_mode: "auto",
    };
  }
  /* Before the `?before=` reader below it, and matched on the route rather than the whole path so
     the first page and a scroll-back both answer. */
  if (splitQuery(path)[0] === `/assistant/chats/${CHAT_ID}`) {
    return { turns: CHAT_TURNS, more: false };
  }
  if (path === `/assistant/chats/${CHAT_RUNNING_ID}/project`) {
    return { cwd: "C:/Projects/nucleos", tools: true, session: "s-preview-running", permission_mode: "auto" };
  }
  if (splitQuery(path)[0] === `/assistant/chats/${CHAT_RUNNING_ID}`) {
    return { turns: CHAT_RUNNING_TURNS, more: false };
  }
  if (path === `/assistant/chats/${CHAT_RUNNING_ID}/tasks`) return RUNNING_TASKS;
  /* Stop agent: the daemon only asks the process, so the preview only says it asked. */
  if (/^\/assistant\/chats\/[^/]+\/tasks\/[^/]+\/stop$/.test(path)) return { stopped: "asked" };
  if (path === "/assistant/turns/2/tools") {
    return {
      did: RUNNING_DID.map((c) =>
        "result" in c ? c : { ...c, result: RUNNING_RESULTS[c.id] ?? null },
      ),
    };
  }
  if (path === "/assistant/2/live") {
    return { text: "", doing: null, did: CHAT_RUNNING_TURNS[0].did, thought: [], thought_tokens: null };
  }
  if (path === `/assistant/chats/${CHAT_HELD_ID}/project`) {
    return { cwd: null, tools: false, session: null, permission_mode: "default" };
  }
  if (splitQuery(path)[0] === `/assistant/chats/${CHAT_HELD_ID}`) {
    return { turns: [], more: false };
  }
  /* Where NucleOS itself lives: the project picker's Root row. */
  if (path === "/home") return { root: "C:/Projects/nucleos" };

  {
    const [base, params] = splitQuery(path);
    if (base === "/web/pages") {
      const q = (params.get("q") ?? "").toLowerCase();
      return WEB_PAGES.filter((p) => q === "" || `${p.title ?? ""} ${p.final_url} ${p.content_md}`.toLowerCase().includes(q)).map(webHit);
    }
    const page = /^\/web\/pages\/(\d+)$/.exec(base);
    if (page) return WEB_PAGES.find((p) => p.id === Number(page[1])) ?? null;
    if (base === "/web/read" && init?.method === "POST") {
      return { ...WEB_PAGES[0], trust: WEB_PAGES[0].trust_at_fetch, from_cache: true };
    }
    if (base === "/web/search" && init?.method === "POST") {
      return { provider: "unavailable", cached: WEB_PAGES.slice(0, 1).map(webHit), results: [] };
    }
  }

  if (path === "/contacts") return CONTACTS;
  if (path === "/contacts/merges") return CONTACT_MERGES;
  if (path === "/teams") return TEAMS;
  if (path === "/team-runs") return RUNS;
  if (path === "/team-triggers") return TRIGGERS;
  if (path === "/team-actions") return ACTIONS;
  if (path === "/vcs/requests") return VCS_REQUESTS;
  if (path === "/decisions?status=open") return OPEN_DECISIONS;
  if (path === "/decisions?status=closed") return HANDLED_DECISIONS;
  if (path.startsWith("/decisions?status=answered")) return [];
  // The preview settles nothing, so every escalated or blocked row is still waiting.
  // The unified queue (waiting rework): the items, what was handled today, and the three writes.
  if (path === "/waiting/items") return PREVIEW_WAITING_ITEMS_ENVELOPE;
  if (path === "/waiting/handled" || path.startsWith("/waiting/handled?")) {
    return previewWaitingHandled(splitQuery(path)[1].get("since"));
  }
  if (init?.method === "POST" && /^\/waiting\/items\/[^/]+\/(choose|answer|reopen)$/.test(path)) return undefined;
  if (path === "/waiting/git") {
    return VCS_REQUESTS.filter(
      (row) =>
        row.status === "escalated" || row.status === "blocked" || row.status === "awaiting_owner",
    );
  }
  /* Matched on the route rather than the whole path: `useScoreboard` always sends
     `?project_id=`, so a `path ===` comparison would never fire. */
  if (splitQuery(path)[0] === "/scoreboard") {
    return SCOREBOARD[splitQuery(path)[1].get("project_id") ?? ""] ?? [];
  }
  if (splitQuery(path)[0] === "/autopilot/judge") {
    const project = splitQuery(path)[1].get("project_id") ?? "";
    return (
      JUDGE_STATUS[project] ?? {
        project_id: project,
        judge: "off",
        rules_error: null,
        readiness: { reviewed: 0, agree: 0, ready: false, by_class: [] },
      }
    );
  }
  if (splitQuery(path)[0] === "/autopilot/judge-resolve") {
    return judgeResolveFixture(splitQuery(path)[1].get("project_id") ?? "");
  }
  if (splitQuery(path)[0] === "/judge-resolutions/unreviewed") {
    return JUDGE_RESOLUTIONS[splitQuery(path)[1].get("project_id") ?? ""] ?? [];
  }
  if (splitQuery(path)[0] === "/judge-verdicts/unreviewed") {
    return JUDGE_VERDICTS[splitQuery(path)[1].get("project_id") ?? ""] ?? [];
  }
  /* Matched on the route: every owner-notes read but the detail carries a query. */
  if (splitQuery(path)[0] === "/owner-notes" && init?.method === undefined) {
    const state = splitQuery(path)[1].get("state") ?? "active";
    return state === "all" ? OWNER_NOTES : OWNER_NOTES.filter((note) => note.state === state);
  }
  if (splitQuery(path)[0] === "/owner-notes/search") {
    const q = (splitQuery(path)[1].get("q") ?? "").toLowerCase();
    return OWNER_NOTES.filter((note) => note.text.toLowerCase().includes(q));
  }
  if (splitQuery(path)[0] === "/owner-notes/graph") {
    if (splitQuery(path)[1].get("include_archived") !== "true") return NOTES_GRAPH;
    return { ...NOTES_GRAPH, notes: OWNER_NOTES } satisfies NotesGraph;
  }
  /* The three reads that sit beside the generic list: matched on the route, query apart. */
  if (splitQuery(path)[0] === "/owner-notes/by-target" && init?.method === undefined) {
    const query = splitQuery(path)[1];
    return notesAbout(query.get("kind") ?? "", query.get("ref") ?? "");
  }
  if (splitQuery(path)[0] === "/owner-notes/review" && init?.method === undefined) return WEEKLY_REVIEW;
  const relatedRoute = /^\/owner-notes\/(\d+)\/related$/.exec(splitQuery(path)[0]);
  if (relatedRoute !== null && init?.method === undefined) {
    const limit = Number(splitQuery(path)[1].get("limit") ?? "8");
    return relatedNotes(Number(relatedRoute[1]))?.slice(0, Number.isFinite(limit) && limit > 0 ? limit : 8) ?? null;
  }
  if (path === "/loadout/preview" && init?.method === "POST") return LOADOUT_PREVIEW;
  /* One agent's or team's context files; the second is gone from disk, which is the case worth photographing. */
  const contextRefs = /^\/context-refs\/(agent|team)\/([^/]+)$/.exec(path);
  if (contextRefs !== null && init?.method === undefined) {
    const [, kind, id] = contextRefs;
    return [
      { id: 1, owner_kind: kind, owner_id: id, path: "C:/Users/ana/AppData/Local/nucleos/files/brief.md", kind: "file", note: "the house style", created_at: ago(2 * DAY), state: "file" },
      { id: 2, owner_kind: kind, owner_id: id, path: "C:/Users/ana/AppData/Local/nucleos/files/old-drafts", kind: "dir", note: null, created_at: ago(5 * DAY), state: "missing" },
    ];
  }
  if (splitQuery(path)[0] === "/loadout/tools" && init?.method === undefined) {
    /* Narrowed the way the núcleo narrows it: by status and by owner. */
    const query = splitQuery(path)[1];
    return LOADOUT_TOOLS.filter(
      (row) =>
        (!query.has("status") || row.status === query.get("status")) &&
        (!query.has("owner_kind") || row.owner_kind === query.get("owner_kind")) &&
        (!query.has("owner_id") || row.owner_id === query.get("owner_id")),
    );
  }
  if (path === "/knowledge") return KNOWLEDGE;
  if (path === "/areas" && init?.method === undefined) return AREA_LIST;
  const areaSlug = /^\/areas\/([^/]+)$/.exec(path);
  if (areaSlug !== null && init?.method === undefined) return AREA_VIEWS[decodeURIComponent(areaSlug[1])] ?? null;
  // Stateless write like every other here: the owner's choice answers, changes nothing.
  if (/^\/agents\/[^/]+\/area$/.test(path) && init?.method === "PUT") return undefined;
  if (splitQuery(path)[0] === "/themes" && init?.method === undefined) {
    const state = splitQuery(path)[1].get("state");
    return THEMES.filter((t) => state === null || t.state === state).map(themeRow);
  }
  const themeId = /^\/themes\/(\d+)(?:\/(accept|refuse|rename|merge|synthesise))?$/.exec(path);
  if (themeId !== null) {
    const found = THEMES.find((t) => t.id === Number(themeId[1])) ?? null;
    if (init?.method === undefined) return themeId[2] === undefined ? found : null;
    // Stateless like every other write here: a decision answers as the núcleo would, changes nothing.
    if (init.method === "POST" && found !== null) {
      if (themeId[2] === "synthesise") return { synthesis: found.synthesis };
      if (themeId[2] !== undefined) return undefined;
    }
    return null;
  }
  if (path === "/capture-requests") return OPEN_CAPTURES;
  if (path === "/capture-requests?state=all") return OPEN_CAPTURES;
  const ownerNote = /^\/owner-notes\/(\d+)$/.exec(path);
  if (ownerNote !== null && init?.method === undefined) return noteDetail(Number(ownerNote[1]));
  if (path === "/council") return COUNCILS;
  if (path === "/council/config") return COUNCIL_CONFIG;
  if (path === "/council/11") return COUNCIL_VIEW;
  if (path === "/proposals") return PROPOSALS;
  if (path === "/proposals/team-actions") return TEAM_ACTION_PROPOSALS;
  if (path === "/proposals/recruits") return RECRUITS;
  if (path === "/agents") return AGENTS;
  if (splitQuery(path)[0] === "/knowledge") {
    /* Narrowed the way the núcleo narrows it: one agent's or team's rows, every status. */
    const [, query] = splitQuery(path);
    if (!query.has("scope_kind")) return KNOWLEDGE;
    return KNOWLEDGE.filter(
      (row) => row.scope_kind === query.get("scope_kind") && row.scope_id === query.get("scope_id"),
    );
  }
  if (path === "/autopilot/budget") {
    /*
      `satisfies` and not a bare literal, because this is the one fixture that
      was ever wrong. Guessed field names cost a white screen: `BudgetLine`
      calls `.toFixed` on `window_spend_usd`, and an invented `spent_usd` is
      `undefined` by the time it gets there — a defect with no stack anyone
      sees, since the boundary catches it and renders an apology instead.

      Every other fixture here goes through a builder returning the app's own
      type, so a field renamed in the núcleo breaks `tsc -b`. This one returned
      an object literal into an `unknown`, which is precisely how it drifted.
      Pinned, the same gate now covers it.
    */
    return {
      limit_usd: 5,
      period: "daily",
      hourly_limit_usd: null,
      per_run_reserve_usd: 0.25,
      time_cost_per_hour_usd: 0,
      window_spend_usd: 4.1,
      hourly_spend_usd: 0.42,
      paused: false,
      reason: null,
      relay_chain_limit_usd: 5,
    } satisfies BudgetView;
  }
  if (path === "/autopilot/quota-brake") {
    if (init?.method === "POST" && typeof init.body === "string") {
      return { ...JSON.parse(init.body), provider: "claude" } satisfies QuotaBrakeView;
    }
    return {
      enabled: false,
      pause_above_percent_5h: 85,
      pause_above_percent_7d: 90,
      provider: "claude",
    } satisfies QuotaBrakeView;
  }

  const next = /^\/team-triggers\/(\d+)\/next$/.exec(path);
  if (next !== null) return TRIGGER_NEXT[Number(next[1])] ?? { next: null, error: null };

  const runView = /^\/team-runs\/([^/]+)$/.exec(path);
  if (runView !== null && init?.method === undefined) return RUN_VIEWS[runView[1]] ?? null;

  const team = /^\/teams\/([^/]+)$/.exec(path);
  if (team !== null && init?.method === undefined) {
    return TEAMS.find((row) => row.id === team[1]) ?? null;
  }

  return [];
}

/** A path and its query, apart. The inspect readers are the only routes with one. */
function splitQuery(path: string): [string, URLSearchParams] {
  const cut = path.indexOf("?");
  if (cut === -1) return [path, new URLSearchParams()];
  return [path.slice(0, cut), new URLSearchParams(path.slice(cut + 1))];
}

/**
 * The routes that answer with text rather than JSON.
 *
 * `get_project_cat` and `get_project_diff` return a bare `String`, so the shell
 * reads them through `apiText` and not `apiFetch`; a JSON body would show a file containing `[]`.
 *
 * `null` means *not a text route*, which is different from a text route with
 * nothing in it: an empty file and a clean tree are both real answers.
 */
export function answerText(path: string): string | null {
  const [route] = splitQuery(path);
  const reader = /^\/projects\/([^/]+)\/(cat|diff)$/.exec(route);
  if (reader === null) return null;
  return reader[2] === "cat" ? FILE : DIFF;
}

/**
 * The paths this núcleo refuses, and with what status.
 *
 * Everything else answers 200, deliberately — see the note on `answer`. The
 * exception is a project with no recorded folder: the inspect routes really do
 * answer 404 for it, and that 404 is one of the three the page is built to tell
 * apart. Left at 200 it would be the one absence nobody could ever photograph.
 */
export function refusal(path: string): number | null {
  const [route, query] = splitQuery(path);
  if (route === "/files" && query.get("path") === "scans") return 500;
  /* No briefing: the shell opens its briefing dialog whenever one answers, and that modal would
     cover every page photographed. Refused, the shell shows nothing, as with a daemon that has none. */
  if (route === "/journal/briefing") return 503;
  const reader = /^\/projects\/([^/]+)\/(ls|cat|grep|diff)$/.exec(route);
  if (reader === null) return null;
  const root = PROJECTS.find((row) => row.project_id === reader[1])?.project_root ?? null;
  return root === null ? 404 : null;
}
