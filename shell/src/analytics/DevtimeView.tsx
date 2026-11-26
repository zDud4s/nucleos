import { useState, type ReactNode } from "react";
import type { AnalyticsDays } from "../data/analytics";
import { useDevtime, useDevtimeFindings, type DevtimeFinding, type DevtimeOverview } from "../data/devtime";
import { compactTokens, humanMinutes } from "../data/project-readings";
import { percentText } from "../lib/format";
import { ErrorNote, Segmented, Skeleton, Table, Td, Th, usd } from "../ui";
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
      : <TopLeaks items={findings.data.items} inProject={projectId !== undefined} />;
  } else {
    body = view === "overview" ? <Overview report={report.data} />
      : view === "timeline" ? <Timeline report={report.data} />
      : view === "scorecard" ? <Scorecard report={report.data} />
      : <Unexplained report={report.data} />;
  }
  return (
    <Card label="Devtime views" className="an-dt">
      <Segmented label="View" value={view} options={VIEWS} onChange={setView} />
      {body}
    </Card>
  );
}

function Overview({ report }: { report: DevtimeOverview }) {
  const { totals, tokens } = report;
  return (
    <Table label="Overview">
      <tbody>
        <tr><Th scope="row">Active time</Th><Td num>{minutes(totals.active_ms)}</Td></tr>
        <tr><Th scope="row">Waste</Th><Td num>{`${minutes(totals.wasted_ms)} · ${percentText(totals.waste_ratio)}`}</Td></tr>
        <tr><Th scope="row">Interruptions</Th><Td num>{percentText(totals.interruption_rate)}</Td></tr>
        <tr><Th scope="row">Estimated cost</Th><Td num>{tokens.cost_usd === null ? "—" : usd(tokens.cost_usd)}</Td></tr>
      </tbody>
    </Table>
  );
}

/** Findings grouped by rule, most cases first: the leaks the owner can pull a lever on. */
function TopLeaks({ items, inProject }: { items: DevtimeFinding[]; inProject: boolean }) {
  const byRule = new Map<string, { first: DevtimeFinding; cases: number }>();
  for (const item of items) {
    if (item.feedback?.verdict === "not_rework") continue;
    const seen = byRule.get(item.rule_id);
    if (seen === undefined) byRule.set(item.rule_id, { first: item, cases: 1 });
    else seen.cases += 1;
  }
  const rows = [...byRule.values()].sort((a, b) => b.cases - a.cases || a.first.rule_id.localeCompare(b.first.rule_id));
  if (rows.length === 0) return <p className="an-note">No leaks in this window.</p>;
  return (
    <Table label="Top leaks">
      <thead>
        <tr><Th>Rule</Th><Th>Lever</Th><Th num>Cases</Th><Th>Precision</Th></tr>
      </thead>
      <tbody>
        {rows.map(({ first, cases }) => (
          <tr key={first.rule_id}>
            <Th scope="row">{first.rule_id}</Th>
            <Td>{first.lever}</Td>
            <Td num>{cases}</Td>
            <Td>{first.rule === null ? "—" : precisionText(first.rule, inProject)}</Td>
          </tr>
        ))}
      </tbody>
    </Table>
  );
}

/** Per day: tasks are not recorded as their own unit yet, so the day is the unit shown. */
function Timeline({ report }: { report: DevtimeOverview }) {
  const days = report.days_series.filter((day) => day.active_ms > 0 || day.turns > 0);
  if (days.length === 0) return <p className="an-note">No sessions in this window.</p>;
  return (
    <>
      <p className="an-note">Tasks are not recorded as a unit yet; each row is one day.</p>
      <Table label="Task timeline">
        <thead>
          <tr><Th>Day</Th><Th num>Active</Th><Th num>Wasted</Th><Th num>Turns</Th></tr>
        </thead>
        <tbody>
          {days.map((day) => (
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

/** Descriptive: sorted by name, never by cost or volume, and every row carries its n. */
function Scorecard({ report }: { report: DevtimeOverview }) {
  const rows = [...report.tokens.by_model].sort((a, b) => a.model.localeCompare(b.model) || a.effort.localeCompare(b.effort));
  if (rows.length === 0) return <p className="an-note">No model usage in this window.</p>;
  return (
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
  );
}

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
