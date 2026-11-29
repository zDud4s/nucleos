import { useState, type ReactNode } from "react";
import type { AnalyticsDays } from "../data/analytics";
import {
  useDevtime, useDevtimeFindings, useMarkFinding,
  type DevtimeDay, type DevtimeFinding, type DevtimeOverview,
} from "../data/devtime";
import {
  barBox, CAUSES, laneOrder, useDevtimeMetrics, useDevtimeTasks, useTaskOverride,
  type DevtimeTask, type TimeMetrics,
} from "../data/devtime-tasks";
import { compactTokens, humanMinutes } from "../data/project-readings";
import { percentText } from "../lib/format";
import { ErrorNote, Segmented, Select, Skeleton, Table, Td, Th, usd } from "../ui";
import { duration, precisionText } from "./devtime-series";
import { Card, unreachable } from "./sections";

/**
 * The devtime route (spec 2026-10-04-devtime-design): five views over the same window and project.
 * Descriptive only: no view ranks models, and a table that has no data says so.
 */

export type DevtimeViewName = "overview" | "leaks" | "timeline" | "scorecard" | "unexplained";

const VIEWS: { value: DevtimeViewName; label: string }[] = [
  { value: "overview", label: "Overview" },
  { value: "leaks", label: "Top leaks" },
  { value: "timeline", label: "Task timeline" },
  { value: "scorecard", label: "Model scorecard" },
  { value: "unexplained", label: "Unexplained" },
];

const minutes = (ms: number) => duration(ms, humanMinutes);

/** What each lever asks the owner to change (spec §5). */
const FIXES: Record<string, string> = {
  model: "Try a different model or effort for this kind of work.",
  spec: "Tighten the spec before the work starts.",
  clarity: "State the goal and the done-criteria up front.",
  verification: "Run the gate earlier, before reporting the work done.",
  dispatch_scope: "Give subagents a narrower scope.",
  machine: "Check the machine: slow commands or contention.",
  precision: "Name exact files and symbols in the request.",
  project_knowledge: "Write the missing project fact into its memory file.",
  environment_knowledge: "Write the missing environment fact into its memory file.",
  estimation: "Size the work before dispatching it.",
  permissions: "Pre-approve the permission the work keeps asking for.",
  discipline: "Hold to the loop: plan, change, verify.",
};
const suggestedFix = (lever: string) => FIXES[lever] ?? "No suggested fix recorded for this lever.";

export interface DevtimeViewProps {
  projectId?: string;
  days: AnalyticsDays;
}

export function DevtimeView({ projectId, days }: DevtimeViewProps) {
  const [view, setView] = useState<DevtimeViewName>("overview");
  const report = useDevtime(projectId, days);
  const findings = useDevtimeFindings(projectId, days, { order: "cost" }, view === "leaks");
  let body: ReactNode;
  if (report.data === undefined) {
    body = report.isError ? (
      <ErrorNote onRetry={() => void report.refetch()} retryLabel="Try again">{unreachable("development time")}</ErrorNote>
    ) : (
      <Skeleton label="Loading development time" lines={6} />
    );
  } else if (view === "leaks") {
    body = findings.data === undefined
      ? findings.isError ? <ErrorNote onRetry={() => void findings.refetch()}>{unreachable("findings")}</ErrorNote>
        : <Skeleton label="Loading findings" lines={3} />
      : <TopLeaks items={findings.data.items} inProject={projectId !== undefined} days={days} />;
  } else {
    body = view === "overview" ? <Overview report={report.data} projectId={projectId} days={days} />
      : view === "timeline" ? <Timeline report={report.data} projectId={projectId} days={days} />
      : view === "scorecard" ? <Scorecard report={report.data} projectId={projectId} days={days} />
      : <Unexplained report={report.data} />;
  }
  return (
    <Card label="Devtime views" className="an-dt">
      <Segmented label="View" value={view} options={VIEWS} onChange={setView} />
      {body}
    </Card>
  );
}

/* --------------------------------------------------------------- overview -- */

/** Monday (UTC) of the day's week. */
export function weekStart(day: string): string {
  const at = new Date(`${day}T00:00:00Z`);
  const back = (at.getUTCDay() + 6) % 7;
  at.setUTCDate(at.getUTCDate() - back);
  return at.toISOString().slice(0, 10);
}

export interface WeekBar { week: string; useful: number; rework: number; avoidable: number; total: number }

/** Days folded into weeks, oldest first: the stacked bar's data. */
export function weeklyBars(days: DevtimeDay[]): WeekBar[] {
  const weeks = new Map<string, WeekBar>();
  for (const day of days) {
    const key = weekStart(day.day);
    const week = weeks.get(key) ?? { week: key, useful: 0, rework: 0, avoidable: 0, total: 0 };
    week.useful += day.by_waste.useful;
    week.rework += day.by_waste.rework;
    week.avoidable += day.by_waste.avoidable;
    week.total += day.by_waste.useful + day.by_waste.rework + day.by_waste.avoidable;
    weeks.set(key, week);
  }
  return [...weeks.values()].sort((a, b) => a.week.localeCompare(b.week));
}

const SEGMENTS = [
  { key: "useful", label: "Useful", color: "var(--ok, #4a8f5a)" },
  { key: "rework", label: "Rework", color: "var(--bad, #c0504d)" },
  { key: "avoidable", label: "Avoidable", color: "var(--warn, #d19a3a)" },
] as const;

function WeeklyBar({ bars }: { bars: WeekBar[] }) {
  const peak = Math.max(...bars.map((bar) => bar.total), 1);
  return (
    <figure aria-label="Weekly time by kind" style={{ margin: 0 }}>
      <div role="img" aria-label="Stacked weekly bar: useful, rework and avoidable time" style={{ display: "flex", alignItems: "flex-end", gap: 6, height: 120 }}>
        {bars.map((bar) => (
          <div key={bar.week} title={`${bar.week}: ${minutes(bar.total)}`} style={{ flex: 1, display: "flex", flexDirection: "column-reverse", height: `${(bar.total / peak) * 100}%` }}>
            {SEGMENTS.map((segment) => (
              <div key={segment.key} style={{ height: `${bar.total === 0 ? 0 : (bar[segment.key] / bar.total) * 100}%`, background: segment.color }} />
            ))}
          </div>
        ))}
      </div>
      <figcaption className="an-note">
        {SEGMENTS.map((segment) => segment.label).join(" · ")}. Weeks start on Monday (UTC): {bars[0]?.week} to {bars[bars.length - 1]?.week}.
      </figcaption>
    </figure>
  );
}

function trendText(now: number | null, before: number | null): string {
  if (now === null || before === null) return "—";
  const points = Math.round((now - before) * 100);
  if (Math.abs(points) < 1) return "level";
  return `${points > 0 ? "up" : "down"} ${Math.abs(points)} points`;
}

const confidenceText = (m: TimeMetrics) => `n = ${m.cases} · ${m.confidence}`;

function Overview({ report, projectId, days }: { report: DevtimeOverview; projectId?: string; days: AnalyticsDays }) {
  const { totals, tokens } = report;
  const metrics = useDevtimeMetrics(projectId, days);
  const bars = weeklyBars(report.days_series);
  const aggregate = metrics.data?.time.aggregate;
  return (
    <>
      <Table label="Overview">
        <tbody>
          <tr><Th scope="row">Active time</Th><Td num>{minutes(totals.active_ms)}</Td></tr>
          <tr><Th scope="row">Waste</Th><Td num>{`${minutes(totals.wasted_ms)} · ${percentText(totals.waste_ratio)}`}</Td></tr>
          <tr><Th scope="row">Waste trend</Th><Td num>{`${trendText(totals.waste_ratio, totals.previous.waste_ratio)} versus the previous ${days} days`}</Td></tr>
          <tr><Th scope="row">Interruptions</Th><Td num>{percentText(totals.interruption_rate)}</Td></tr>
          <tr><Th scope="row">Estimated cost</Th><Td num>{tokens.cost_usd === null ? "—" : usd(tokens.cost_usd)}</Td></tr>
          {aggregate === undefined ? null : (
            <>
              <tr><Th scope="row">Avoidable fraction</Th><Td num>{`${percentText(aggregate.avoidable_fraction)} · ${confidenceText(aggregate)}`}</Td></tr>
              <tr><Th scope="row">Flow efficiency</Th><Td num>{`${percentText(aggregate.flow_efficiency)} · ${confidenceText(aggregate)}`}</Td></tr>
            </>
          )}
        </tbody>
      </Table>
      {bars.length === 0 ? <p className="an-note">No sessions in this window.</p> : <WeeklyBar bars={bars} />}
    </>
  );
}

/* ------------------------------------------------------------------ leaks -- */

interface Leak { first: DevtimeFinding; cases: number; examples: DevtimeFinding[] }

/** Findings grouped by rule, most cases first. A finding the owner marked "not rework" is out. */
export function groupLeaks(items: DevtimeFinding[]): Leak[] {
  const byRule = new Map<string, Leak>();
  for (const item of items) {
    if (item.feedback?.verdict === "not_rework") continue;
    const seen = byRule.get(item.rule_id);
    if (seen === undefined) byRule.set(item.rule_id, { first: item, cases: 1, examples: [item] });
    else {
      seen.cases += 1;
      if (seen.examples.length < 3) seen.examples.push(item);
    }
  }
  return [...byRule.values()].sort((a, b) => b.cases - a.cases || a.first.rule_id.localeCompare(b.first.rule_id));
}

function TopLeaks({ items, inProject, days }: { items: DevtimeFinding[]; inProject: boolean; days: AnalyticsDays }) {
  const mark = useMarkFinding(days);
  const rows = groupLeaks(items);
  if (rows.length === 0) return <p className="an-note">No leaks in this window.</p>;
  return (
    <Table label="Top leaks">
      <thead>
        <tr><Th>Rule</Th><Th>Lever</Th><Th num>Cases</Th><Th>Precision</Th><Th>Example turns</Th><Th>Suggested fix</Th></tr>
      </thead>
      <tbody>
        {rows.map(({ first, cases, examples }) => (
          <tr key={first.rule_id}>
            <Th scope="row">{first.rule_id}</Th>
            <Td>{first.lever}</Td>
            <Td num>{cases}</Td>
            <Td>{first.rule === null ? "—" : precisionText(first.rule, inProject)}</Td>
            <Td>
              {examples.map((example) => (
                <div key={example.finding_key}>
                  <a href={`#devtime-finding-${encodeURIComponent(example.finding_key)}`}>{`${example.day} · ${minutes(example.cost_ms)}`}</a>
                  {" "}
                  <button type="button" onClick={() => mark.mutate({ findingKey: example.finding_key, verdict: "not_rework", cause: null })}>Not rework</button>
                  <label>
                    <span className="an-note">Cause </span>
                    <Select
                      density="sm"
                      aria-label={`Cause for ${example.day} ${first.rule_id}`}
                      value={example.feedback?.cause ?? ""}
                      onChange={(event) => {
                        if (event.target.value !== "") mark.mutate({ findingKey: example.finding_key, verdict: "confirmed", cause: event.target.value });
                      }}
                    >
                      <option value="">Inferred</option>
                      {CAUSES.map((cause) => <option key={cause} value={cause}>{cause}</option>)}
                    </Select>
                  </label>
                </div>
              ))}
            </Td>
            <Td>{suggestedFix(first.lever)}</Td>
          </tr>
        ))}
      </tbody>
    </Table>
  );
}

/* --------------------------------------------------------------- timeline -- */

const WASTE_COLOR: Record<string, string> = { rework: "var(--bad, #c0504d)", avoidable: "var(--warn, #d19a3a)" };

function TaskGantt({ task }: { task: DevtimeTask }) {
  const override = useTaskOverride();
  const [name, setName] = useState(task.name ?? "");
  const lanes = laneOrder(task.spans);
  const label = task.name ?? `Task from turn ${task.first_seq}`;
  const edit = (kind: "join" | "split" | "rename") =>
    override.mutate({ sessionId: task.session_id, turnSeq: task.first_seq, kind, name: kind === "rename" ? name : null });
  return (
    <section aria-label={label}>
      <h4>{label}</h4>
      <p className="an-note">
        {`${minutes(task.metrics.active_ms)} active · avoidable ${percentText(task.metrics.avoidable_fraction)} · ${task.confidence}`}
      </p>
      {lanes.map((lane) => (
        <div key={lane} style={{ display: "flex", gap: 6, alignItems: "center" }}>
          <span className="an-note" style={{ width: 90 }}>{lane}</span>
          <div role="img" aria-label={`Lane ${lane}`} style={{ position: "relative", flex: 1, height: 14 }}>
            {task.spans.filter((span) => span.lane === lane).map((span, index) => {
              const box = barBox(span, task.started_ms, task.ended_ms);
              return (
                <div
                  key={index}
                  title={`${span.kind}${span.waste === null ? "" : ` · ${span.waste}`}`}
                  data-waste={span.waste ?? "useful"}
                  style={{ position: "absolute", left: `${box.left}%`, width: `${box.width}%`, height: "100%", background: WASTE_COLOR[span.waste ?? ""] ?? "var(--muted, #8a9099)" }}
                />
              );
            })}
          </div>
        </div>
      ))}
      <div>
        <button type="button" onClick={() => edit("join")}>Join with the previous task</button>
        <button type="button" onClick={() => edit("split")}>Split here</button>
        <input aria-label={`Name for ${label}`} value={name} maxLength={120} onChange={(event) => setName(event.target.value)} />
        <button type="button" disabled={name.trim() === ""} onClick={() => edit("rename")}>Rename</button>
      </div>
    </section>
  );
}

function Timeline({ report, projectId, days }: { report: DevtimeOverview; projectId?: string; days: AnalyticsDays }) {
  const tasks = useDevtimeTasks(projectId, days);
  if (tasks.data !== undefined && tasks.data.tasks.length > 0) {
    const { precision } = tasks.data;
    return (
      <>
        <p className="an-note">
          {precision.precision === null
            ? "Boundary inference: too few corrections to judge."
            : `Boundary inference: ${percentText(precision.precision)} of ${precision.proposed} proposed boundaries kept.`}
        </p>
        {tasks.data.tasks.map((task) => <TaskGantt key={`${task.session_id}:${task.first_seq}`} task={task} />)}
      </>
    );
  }
  const rows = report.days_series.filter((day) => day.active_ms > 0 || day.turns > 0);
  if (rows.length === 0) return <p className="an-note">No sessions in this window.</p>;
  return (
    <>
      <p className="an-note">Tasks are not available yet; each row is one day.</p>
      <Table label="Task timeline">
        <thead>
          <tr><Th>Day</Th><Th num>Active</Th><Th num>Wasted</Th><Th num>Turns</Th></tr>
        </thead>
        <tbody>
          {rows.map((day) => (
            <tr key={day.day}>
              <Th scope="row">{day.day}</Th>
              <Td num>{minutes(day.active_ms)}</Td>
              <Td num>{minutes(day.wasted_ms)}</Td>
              <Td num>{day.turns}</Td>
            </tr>
          ))}
        </tbody>
      </Table>
    </>
  );
}

/* -------------------------------------------------------------- scorecard -- */

/**
 * Descriptive: sorted by name, never by cost or volume, and every row carries its n. Tokens, not
 * dollars, until a price table exists. First-pass success is the gate/test verdict, never the agent's word.
 */
function Scorecard({ report, projectId, days }: { report: DevtimeOverview; projectId?: string; days: AnalyticsDays }) {
  const metrics = useDevtimeMetrics(projectId, days);
  const rows = [...report.tokens.by_model].sort((a, b) => a.model.localeCompare(b.model) || a.effort.localeCompare(b.effort));
  const firstPass = metrics.data?.first_pass ?? [];
  if (rows.length === 0 && firstPass.length === 0) return <p className="an-note">No model usage in this window.</p>;
  return (
    <>
      <Table label="Model scorecard">
        <thead>
          <tr><Th>Model</Th><Th>Effort</Th><Th num>n (messages)</Th><Th num>Tokens</Th></tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={`${row.model}:${row.effort}`}>
              <Th scope="row">{row.model === "unknown" ? "Unknown" : row.model}</Th>
              <Td>{row.effort === "unknown" ? "—" : row.effort}</Td>
              <Td num>{row.messages}</Td>
              <Td num>{compactTokens(row.input + row.cache_read + row.cache_creation + row.output)}</Td>
            </tr>
          ))}
        </tbody>
      </Table>
      {firstPass.length === 0 ? null : (
        <Table label="First-pass success" caption="First-pass success by model, subagent type and effort, from the gate or test result. Descriptive: not a ranking.">
          <thead>
            <tr><Th>Model</Th><Th>Subagent</Th><Th>Effort</Th><Th num>n</Th><Th num>Passed</Th><Th num>Failed</Th><Th num>Not measured</Th><Th num>First pass</Th></tr>
          </thead>
          <tbody>
            {firstPass.map((row) => (
              <tr key={`${row.model}:${row.agent_type}:${row.effort}`}>
                <Th scope="row">{row.model}</Th>
                <Td>{row.agent_type}</Td>
                <Td>{row.effort === "unknown" ? "—" : row.effort}</Td>
                <Td num>{row.n}</Td>
                <Td num>{row.passed}</Td>
                <Td num>{row.failed}</Td>
                <Td num>{row.not_measured}</Td>
                <Td num>{percentText(row.first_pass)}</Td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
    </>
  );
}

/* ------------------------------------------------------------ unexplained -- */

function Unexplained({ report }: { report: DevtimeOverview }) {
  const unexplained = report.unexplained;
  if (unexplained === undefined || unexplained.items.length === 0) return <p className="an-note">No unexplained slow turns in this window.</p>;
  return (
    <Table label="Unexplained">
      <thead>
        <tr><Th>Day</Th><Th>Class</Th><Th num>Calls</Th><Th num>Active</Th><Th num>Explained</Th></tr>
      </thead>
      <tbody>
        {unexplained.items.map((item) => (
          <tr key={`${item.project_id}:${item.started_at}`}>
            <Th scope="row">{item.day}</Th>
            <Td>{item.turn_class}</Td>
            <Td num>{item.calls}</Td>
            <Td num>{minutes(item.active_ms)}</Td>
            <Td num>{minutes(item.explained_ms)}</Td>
          </tr>
        ))}
      </tbody>
    </Table>
  );
}
