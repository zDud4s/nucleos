import { useId, useState } from "react";
import { isApiRefusal } from "../data/client";
import {
  DEFAULT_DAYS,
  WINDOWS,
  useAnalytics,
  useQuotaHistory,
  type AnalyticsDays,
  type AnalyticsSection,
  type AnalyticsReport,
  type QuotaHistory,
} from "../data/analytics";
import { clockText } from "../lib/when";
import { Button, Segmented, Skeleton, StateView, StaleNote, StatCard, Tip, useDelayedLoading } from "../ui";
import { DetailPanel, MetricCard, QuotaSection, TopRunsSection, metrics, unreachable, type MetricKey } from "./sections";
import { PipelineSection } from "./PipelineSection";
import { DevtimeSection } from "./DevtimeSection";
import { ContextFitSection } from "./ContextFitSection";
import { MachineFilter } from "../ui/MachineFilter";
import { DevtimeView } from "./DevtimeView";
import "./analytics.css";

/**
 * Trends, for the whole machine or one project.
 *
 * One component in two places: the `/analytics` page (global, window in `?days=`) and a project's
 * Analytics mode (`projectId` set, window in local state). Global breaks cost down by project and
 * adds quota; a project breaks it down by mode and has no quota.
 *
 * The window and the section are each controlled when their value and change handler are passed
 * (the page, which keeps both in the address) and local otherwise (the Workspace mode). One section
 * is drawn at a time: Summary, Pipeline or Development time, chosen in the toolbar.
 *
 * Numbers first: four metric cards, each a button that opens its chart in the one detail panel
 * under them (spend by default, and always exactly one), then the costliest sessions and quota.
 */

export interface AnalyticsViewProps {
  projectId?: string;
  days?: AnalyticsDays;
  onDaysChange?: (days: AnalyticsDays) => void;
  section?: AnalyticsSection;
  onSectionChange?: (section: AnalyticsSection) => void;
  /** One machine's id; absent is every machine. Controlled with `onMachineChange`, else local. */
  machine?: string;
  onMachineChange?: (machine: string | undefined) => void;
}

const SECTION_OPTIONS: { value: AnalyticsSection; label: string }[] = [
  { value: "summary", label: "Summary" },
  { value: "pipeline", label: "Pipeline" },
  { value: "devtime", label: "Development time" },
  { value: "context-fit", label: "Context fit" },
];

/**
 * The totals here and the autonomy ceiling's are built differently, on purpose. Behind the
 * "About these numbers" disclosure beside the range, rather than a paragraph over the numbers.
 */
const COVERAGE =
  "Every run counts here, in every mode. The global autonomy ceiling counts only some modes, so these totals can be higher than its. Run cost is dated by when a run finished; the ceiling dates it by when it started. The judge's cost is included as its own part, dated by its verdict.";

export function AnalyticsView({ projectId, days: asked, onDaysChange, section: askedSection, onSectionChange, machine: askedMachine, onMachineChange }: AnalyticsViewProps) {
  const [localMachine, setLocalMachine] = useState<string | undefined>(undefined);
  const machine = onMachineChange === undefined ? localMachine : askedMachine;
  const chooseMachine = onMachineChange ?? setLocalMachine;
  const [local, setLocal] = useState<AnalyticsDays>(DEFAULT_DAYS);
  // Kept across a window change and a refetch: switching 30 to 7 days keeps the chart being read.
  const [open, setOpen] = useState<MetricKey>("cost");
  const days = asked ?? local;
  const choose = onDaysChange ?? setLocal;
  const [localSection, setLocalSection] = useState<AnalyticsSection>("summary");
  const section = askedSection ?? localSection;
  const chooseSection = onSectionChange ?? setLocalSection;
  const global = projectId === undefined;
  const report = useAnalytics(projectId, days, machine);
  const quota = useQuotaHistory(days, global, machine);
  const data = report.data;
  const base = `an-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const runsId = `${base}-runs`;

  return (
    <div className={global ? "an-view" : "an-view ws-page an-project"}>
      <div className="an-head">
        <Segmented
          label="Section"
          value={section}
          options={global ? SECTION_OPTIONS : SECTION_OPTIONS.filter((option) => option.value !== "context-fit")}
          onChange={(option) => {
            if (option !== section) chooseSection(option);
          }}
        />
        <MachineFilter value={machine} onChange={chooseMachine} />
        <div className="an-range">
          <Segmented
            label="Window"
            value={days}
            options={WINDOWS.map((option) => ({ value: option, label: `${option} days` }))}
            onChange={(option) => {
              if (option !== days) choose(option);
            }}
          />
          <div className="an-head-note-line">
            <p
              className="an-head-note"
              title={
                data === undefined
                  ? "Days in UTC"
                  : `Days in UTC · read at ${clockText(report.dataUpdatedAt)}`
              }
            >
              {data === undefined ? "UTC" : `${data.window.from} to ${data.window.to}`}
            </p>
            {data === undefined || data.counted.modes === "all" ? <Tip tip={COVERAGE} name="About these numbers" /> : null}
          </div>
        </div>
      </div>
      {section === "summary" ? (
        <section className="an-runs" aria-labelledby={`${runsId}-title`}>
          <h2 id={`${runsId}-title`} className="an-runs-title">
            Summary
          </h2>
          <Readout
            data={data}
            failed={report.isError}
            missing={isApiRefusal(report.error) && report.error.status === 404}
            updatedAt={report.dataUpdatedAt}
            global={global}
            quota={quota.data}
            quotaFailed={quota.isError}
            quotaUpdatedAt={quota.dataUpdatedAt}
            open={open}
            onOpen={setOpen}
            onRetry={() => void report.refetch()}
            onRetryQuota={() => void quota.refetch()}
          />
        </section>
      ) : null}
      {/* Its own query and its own failure: the pipeline never goes down with the run analytics. */}
      {section === "pipeline" ? <PipelineSection projectId={projectId} days={days} /> : null}
      {/* Likewise development time. */}
      {section === "devtime" ? (
        <>
          <DevtimeSection projectId={projectId} days={days} machine={machine} />
          <DevtimeView projectId={projectId} days={days} />
          {/* Context fit sits next to devtime: both measure how a tree was worked. Global route only. */}
          {global ? <ContextFitSection days={days} anchor="context-fit-devtime" /> : null}
        </>
      ) : null}
      {/* Likewise context fit; its route is global, so a project's view has no such section. */}
      {section === "context-fit" && global ? <ContextFitSection days={days} /> : null}
    </div>
  );
}

/** An em dash and a reason, never a zero — `ModeState`'s `Absent`, which that file does not export. */
function Absent({ label, why }: { label: string; why: string }) {
  return <StatCard label={label} value={undefined} detail={why} />;
}

interface ReadoutProps {
  data: AnalyticsReport | undefined;
  failed: boolean;
  missing: boolean;
  updatedAt: number;
  global: boolean;
  quota: QuotaHistory | undefined;
  quotaFailed: boolean;
  quotaUpdatedAt: number;
  open: MetricKey;
  onOpen: (metric: MetricKey) => void;
  onRetry: () => void;
  onRetryQuota: () => void;
}

/** Absent, refused, stale and read are four different answers, and never render as one. */
function Readout({ data, failed, missing, updatedAt, global, quota, quotaFailed, quotaUpdatedAt, open, onOpen, onRetry, onRetryQuota }: ReadoutProps) {
  const panelId = `an-detail-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const showSkeleton = useDelayedLoading(data === undefined && !failed && !missing);
  if (data === undefined) {
    // A 404 only means "no such project" when a project was asked for; the global page has none to miss.
    if (missing && !global) return <Absent label="Analytics" why="No project by that name." />;
    if (failed || missing) {
      return (
        <StateView
          kind="error"
          title={unreachable("analytics")}
          action={
            <Button variant="ghost" onClick={onRetry}>
              Retry
            </Button>
          }
        />
      );
    }
    // Height reserved for the cards and the panel, so the page does not jump when they land.
    // Mirrors the loaded page: four KPI cards, the full-width chart panel, then the lower row.
    // Drawn only once the read has taken a moment, so a fast one never flashes grey.
    if (!showSkeleton) return null;
    return (
      <>
        <Skeleton label="Loading analytics" variant="cards" count={4} gridClassName="an-metrics" height="11.125rem" />
        <Skeleton label="Loading the chart" variant="cards" count={1} gridClassName="an-detail-skeleton" height="21.875rem" />
        <Skeleton
          label="Loading the lower section"
          variant="cards"
          count={global ? 2 : 1}
          gridClassName={global ? "an-lower an-lower-split" : "an-lower"}
          height="18.75rem"
        />
      </>
    );
  }
  return (
    <>
      {failed ? <StaleNote dataUpdatedAt={updatedAt} /> : null}
      <div className="an-metrics">
        {metrics(data).map((metric) => (
          <MetricCard
            key={metric.key}
            metric={metric}
            open={metric.key === open}
            controls={panelId}
            // Clicking the open card keeps it open: there is no "none", so the page never loses its chart.
            onOpen={() => onOpen(metric.key)}
          />
        ))}
      </div>
      {/* A project's chart and its costliest sessions share a row (`.an-board`); the global page stacks them as before. */}
      <div className={global ? "an-flat" : "an-board"}>
        <DetailPanel id={panelId} report={data} metric={open} />
        <div className={global ? "an-lower an-lower-split" : "an-lower"}>
          <TopRunsSection report={data} />
          {global ? (
            <QuotaSection
              report={data}
              history={quota}
              failed={quotaFailed}
              staleSince={quota !== undefined && quotaFailed ? quotaUpdatedAt : undefined}
              onRetry={onRetryQuota}
            />
          ) : null}
        </div>
      </div>
    </>
  );
}
