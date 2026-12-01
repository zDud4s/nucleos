import { Link } from "@tanstack/react-router";
import type { CSSProperties } from "react";
import {
  compactTokens,
  efficiencyTrend,
  gateShare,
  humanMinutes,
  useProjectReadings,
  type ProjectReadings,
} from "../data/project-readings";
import { useBudget, useKillSwitch, useProjects } from "../data/system";
import { driftingWorkflows, useProjectWorkflows } from "../data/workflows";
import { clockText } from "../lib/when";
import { Section, StaleNote, StateView, StatCard } from "../ui";
import { AutopilotRules } from "./AutopilotRules";
import { Automations } from "./Automations";
import { GateTargets } from "./GateTargets";
import { LocalOrigins } from "./LocalOrigins";
import { Branches } from "./Branches";
import { Commands } from "./Commands";
import { Occupancy } from "./Occupancy";
import { TestsMap } from "./TestsMap";
import { WorkflowSummary } from "./Workflows";
import { leadingConcern, toneFor, type LeadingConcern, type ProjectConcerns } from "./priority";
import { DAEMON_NAME } from "../copy";
// The shared frame first, so this tab's own sheet always lands after it in the cascade.
import "../pages/workspace.css";
import "./mode-state.css";

/**
 * "How is this now?"
 *
 * One section always leads: every screen answers *is everything all right?* first, and exceptions
 * dominate while the normal disappears, so the top of this page depends on the state.
 *
 * **The invariant:** the sections below are in the same order and all present whatever the state
 * is; only the weight of the top one changes. That stops the page jumping when a proposal arrives
 * mid-scroll, and a test renders both states and compares the set of panels.
 */

export interface ModeStateProps {
  projectId: string;
  /** Has the roster answered at all? Before it has, nothing here is a measurement. */
  answered: boolean;
}

export function ModeState({ projectId, answered }: ModeStateProps) {
  const projects = useProjects();
  const killSwitch = useKillSwitch();
  const budget = useBudget();
  const workflows = useProjectWorkflows(projectId);

  const project = projects.data?.find((row) => row.project_id === projectId);

  /**
   * What is known, and only what is known.
   *
   * Three of the six are real. The other three are passed as "nothing seen" because no route
   * answers them yet, and the calm sentence below is written to claim nothing about them.
   *
   * **The readings endpoint does not fill the gate one, deliberately.** It reports how many gates
   * failed in thirty days, a tally and not a live concern: a failure rescued the same afternoon
   * three weeks ago would make this page shout for the rest of the month. The concern needs
   * failures nothing has picked up, a different question about different rows.
   *
   * **Workflow drift is two of the four standings, not three.** `drifted` and `missing` are both
   * *the thing this project pinned is not the thing it has*. An ejected copy is neither: it is a
   * deliberate decision, and leading with it would teach people to stop reading the top.
   */
  const concerns: ProjectConcerns | null =
    !answered || project === undefined
      ? null
      : {
          killSwitch: killSwitch.data?.engaged === true,
          budgetPaused: budget.data?.paused === true,
          openProposals: project.open_review_items,
          failedGatesWithoutRescue: 0,
          interruptedRuns: 0,
          workflowDrift: driftingWorkflows(workflows.data).length > 0,
        };

  const leading = leadingConcern(concerns);

  return (
    <div className="ws-page ws-state">
      <Leading
        concern={leading}
        project={projectId}
        budgetReason={budget.data?.reason ?? null}
        staleSince={projects.isError && projects.data !== undefined ? projects.dataUpdatedAt : null}
      />

      {/*
        The title line carries the reading's age and the way to the trends. Four numbers answer
        "how is it now"; the trend behind them is a mode of its own, so the link is not a fifth
        card, and it is there whether this read worked or not: the trends come from another route.
      */}
      <section aria-label="Readings" className="ui-section ws-readings">
        <div className="ws-section-head">
          <h2 className="ui-section-title">Readings</h2>
          <ReadingsAside projectId={projectId} />
        </div>
        <Readings projectId={projectId} />
      </section>

      {/* Main: where the work is (slots, branches). Side: how the project is set up. */}
      <div className="ws-split">
        <div className="ws-split-main">
          <Section label="Occupancy">
            <Occupancy projectId={projectId} />
          </Section>

          <Section label="Branches">
            <Branches projectId={projectId} />
          </Section>
        </div>

        <div className="ws-split-side">
          <div className="ws-setup-card">
            <h2 className="ws-setup-head">Setup</h2>
            <div className="ws-group ws-setup">
              <Section label="Workflow">
                <WorkflowSummary projectId={projectId} />
              </Section>

              <Section label="Commands">
                <Commands projectId={projectId} />
              </Section>

              <Section label="Autopilot rules">
                <AutopilotRules projectId={projectId} />
              </Section>

              <Section label="Gate targets">
                <GateTargets projectId={projectId} />
              </Section>

              <Section label="Browser origins">
                <LocalOrigins projectId={projectId} />
              </Section>

              <Section label="Automations">
                <Automations projectId={projectId} />
              </Section>

              <Section label="Test map">
                <TestsMap projectId={projectId} />
              </Section>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

const CONCERN_TEXT: Record<string, string> = {
  "kill-switch": "The kill switch is engaged. Nothing autonomous starts, here or anywhere.",
  "budget-paused": "The budget is holding work.",
  "proposal-waiting": "Waiting on you.",
  "gate-failed": "A gate failed and nobody has picked it up.",
  "run-interrupted": "A run stopped without finishing and without being asked to.",
  "workflow-drift": "This project's workflow differs from the bundle it references.",
};

/**
 * The first paragraph — the one section whose weight changes.
 *
 * Calm is a sentence with air around it: no box, no border, no colour. Anything demanding a decision
 * becomes the page's **one** raised layer; elevation is scarce, so it means something.
 *
 * "Raised" is a rung (Working up to Raised) plus the state's own edge, not a shadow: depth is the
 * neutral ladder and `--shadow-float` is applied to nothing else. In the light theme the rung is
 * not a colour change at all (Working and Raised are both `#ffffff`), so the border carries the
 * whole boundary and is not optional here.
 *
 * `unknown` is neither: a project the shell has not heard about is not calm, and saying so would
 * report a measurement nobody took.
 */
function Leading({
  concern,
  project,
  budgetReason,
  staleSince,
}: {
  concern: LeadingConcern;
  project: string;
  budgetReason: string | null;
  /**
   * When the roster last answered, if its latest poll failed.
   *
   * The top of the page is drawn from the roster, and "Nothing waiting on you" from a roster that
   * stopped answering five minutes ago is a claim about now made from a reading of then. The
   * sentence stays — blanking it would be the louder lie — and the note under it says how old it is.
   */
  staleSince: number | null;
}) {
  const tone = toneFor(concern.kind);
  const stale = staleSince === null ? null : <StaleNote dataUpdatedAt={staleSince} />;

  return (
    <section aria-label="Leading" aria-live="polite" className="min-h-16">
      {concern.kind === "unknown" ? (
        <p className="font-display text-lg text-text-faint">Reading {project}…</p>
      ) : concern.kind === "calm" ? (
        /*
          What it does NOT say matters as much as what it does. There is no "gate green" and no
          "delivered on time" here. Those readings exist now, but they are thirty-day tallies, and a
          calm line that turned a month's average into a claim about right now would be reassuring
          about something it did not check.
        */
        <>
          <p className="font-display text-lg leading-snug text-text-muted">
            Nothing waiting on you in {project}.
          </p>
          {stale}
        </>
      ) : (
        /*
          One line, not a band. The tinted block this replaced was the loudest thing on the page and
          the owner hated it: the concern is a sentence with a dot in its tone, and a count is a
          link to the queue — weight by position and type, not by a filled surface.
        */
        <div
          role="status"
          className="ws-lead"
          style={{ "--ws-lead-tone": `var(--tone-${tone}-fg)` } as CSSProperties}
        >
          {/*
            A count is the one concern with somewhere to go: those proposals are rows in the
            Waiting queue, and the sentence naming them should be the way there, narrowed to
            this project. A kill switch or a budget hold has no queue behind it, so it stays a
            paragraph — a link that led nowhere would be a promise the page cannot keep.
          */}
          {concern.count === null ? (
            <p className="ws-lead-line">{CONCERN_TEXT[concern.kind]}</p>
          ) : (
            <Link to="/waiting" search={{ project }} className="ws-lead-line ws-lead-door">
              {concern.count} {concern.count === 1 ? "decision" : "decisions"} waiting on you.
              <span aria-hidden="true" className="ws-chevron" />
            </Link>
          )}
          {concern.kind === "budget-paused" && budgetReason !== null ? (
            <p className="ws-foot">{budgetReason}</p>
          ) : null}
          {stale}
        </div>
      )}
    </section>
  );
}

/**
 * Four readings, in one row, gate first.
 *
 * The gate is the one reading with a verdict, so it leads the row, and when it has failures its
 * clause is the section's one red line. The other three are context at the same size.
 *
 * Every one of them can be absent, and absent is drawn as an em dash with a reason under it (a
 * project too new to have a month behind it is the ordinary case).
 *
 * **Refused, stale and absent are three different things here**, and principle 4 is that they never
 * render as one. A read that failed says so once, for the row, rather than four em dashes that
 * would claim four measurements came back empty; a read that failed after a good one keeps the
 * numbers and dates them; and a row that answered says when, because it is read once when the mode
 * opens and not polled, so "now" is exactly what it cannot claim.
 */
function Readings({ projectId }: { projectId: string }) {
  const readings = useProjectReadings(projectId);
  const data = readings.data;

  if (readings.isError && data === undefined) {
    return (
      <StateView
        kind="error"
        size="inline"
        title="No readings"
        detail={`The ${DAEMON_NAME} gave no reply for this project's readings`}
      />
    );
  }

  return (
    <div className="ws-metrics">
      <GateReading data={data} />
      <DeliveredReading data={data} />
      <CostReading data={data} />
      <EfficiencyReading data={data} />
    </div>
  );
}

/**
 * The Readings title line's trailing side: when the numbers were read, and the way to the trends.
 *
 * The age is read once when the mode opens and not polled, so "now" is exactly what it cannot
 * claim; a read that failed after a good one dates the numbers instead. The link is a way to
 * another route, so it stays whether or not this read worked.
 */
function ReadingsAside({ projectId }: { projectId: string }) {
  const readings = useProjectReadings(projectId);
  const data = readings.data;
  // The sentence comes only from an answer: while the read is pending, or refused with nothing to
  // show, no time is claimed for a read that has not happened.

  return (
    <div>
      {data === undefined ? null : readings.isError ? (
        <StaleNote dataUpdatedAt={readings.dataUpdatedAt} />
      ) : (
        <p
          className="font-mono text-xs text-text-faint"
          title={`Last ${data.window_days} days, read at ${clockText(readings.dataUpdatedAt)}.`}
        >
          {`${data.window_days} days`}
        </p>
      )}
      <Link to={`/projects/${projectId}/analytics`} className="ws-trends-link">
        See trends
      </Link>
    </div>
  );
}

/**
 * An em dash and a reason, never a zero.
 *
 * A reading nobody took and a reading that came back zero are opposite facts, and the whole point
 * of the never-collapse contract is that the second must not be able to impersonate the first.
 * `StatCard` draws the dash for an `undefined` value, so this is only the card with its reason.
 */
function Absent({ label, why }: { label: string; why: string }) {
  return <StatCard label={label} value={undefined} detail={why} />;
}

const TREND_TEXT = {
  improved: "fewer tokens than the month before",
  worsened: "more tokens than the month before",
  level: "level with the month before",
  unknown: "",
} as const;

function EfficiencyReading({ data }: { data: ProjectReadings | undefined }) {
  const label = "Token efficiency";
  if (data === undefined) return <Absent label={label} why="reading…" />;

  const { efficiency } = data;
  if (efficiency.median_total_tokens === null) {
    return (
      <Absent
        label={label}
        why={
          efficiency.unmeasured_runs > 0
            ? `${efficiency.unmeasured_runs} runs in the last ${data.window_days} days, none reporting usage`
            : `nothing finished in the last ${data.window_days} days`
        }
      />
    );
  }

  const trend = efficiencyTrend(efficiency);
  return (
    <StatCard
      label={label}
      value={compactTokens(efficiency.median_total_tokens)}
      detail="median per session"
      bar={
        <p
          className="ui-stat-detail"
          title={
            `${efficiency.measured_runs} measured` +
            (efficiency.unmeasured_runs > 0
              ? `, ${efficiency.unmeasured_runs} reporting no usage`
              : "") +
            (trend === "unknown" ? "" : ` · ${TREND_TEXT[trend]}`)
          }
        >
          {efficiency.measured_runs} measured
          {/*
            Said out loud whenever there are any. Silence about the runs that reported nothing would
            let the median look as though it covered everything. The full sentence, and the trend,
            sit in the title: the line itself is a label and a value.
          */}
          {efficiency.unmeasured_runs > 0 ? ` · ${efficiency.unmeasured_runs} unreported` : ""}
        </p>
      }
    />
  );
}

function CostReading({ data }: { data: ProjectReadings | undefined }) {
  if (data === undefined) return <Absent label="Cost" why="reading…" />;
  if (data.cost.runs === 0) {
    return <Absent label="Cost" why={`nothing started in the last ${data.window_days} days`} />;
  }
  return (
    <StatCard
      label="Cost"
      value={`$${data.cost.usd.toFixed(2)}`}
      detail={`over ${data.cost.runs} ${data.cost.runs === 1 ? "run" : "runs"}, ${data.window_days} days`}
    />
  );
}

/**
 * The gate, as a proportion of what was actually judged.
 *
 * `no_gate` is outside the bar and stated separately. A project with fifty ungated runs and two
 * failures is not 96% green: it is two failures out of two measurements, and the fifty are a
 * different fact — nobody ever defined green here — which deserves its own sentence rather than a
 * silent cushion.
 */
function GateReading({ data }: { data: ProjectReadings | undefined }) {
  if (data === undefined) return <Absent label="Gate" why="reading…" />;

  const share = gateShare(data.gate);
  if (share.judged === 0) {
    return (
      <Absent
        label="Gate"
        why={
          data.gate.no_gate > 0
            ? `${data.gate.no_gate} runs, no gate command configured`
            : `nothing judged in the last ${data.window_days} days`
        }
      />
    );
  }

  const { passed, failed, errored, no_gate } = data.gate;
  return (
    <StatCard
      label="Gate"
      value={`${Math.round(share.passed * 100)}%`}
      detail={`of ${share.judged} judged`}
      bar={
        <>
          {/*
            A gauge, and so an image with words: the three widths are the whole of what it says,
            and a screen reader given three unlabelled spans is given nothing.
          */}
          <div
            role="img"
            aria-label={`${passed} passed, ${failed} failed, ${errored} could not run, of ${share.judged} judged`}
            className="mt-1 flex h-1.5 overflow-hidden rounded-pill bg-surface-sunken shadow-[inset_0_0_0_1px_var(--border)]"
          >
            <span style={{ width: `${share.passed * 100}%` }} className="bg-tone-active-fg" />
            <span style={{ width: `${share.failed * 100}%` }} className="bg-tone-danger-fg" />
            {/*
              A third colour, not a second. A gate that could not run is not a gate that said no, and
              the two sharing a red would tell somebody their tests broke when the measurement did.
            */}
            <span style={{ width: `${share.errored * 100}%` }} className="bg-tone-paused-fg" />
          </div>
          {/*
            The verdict, in words, and red when something failed — the one wrong fact in this row,
            carried by the clause and not by the figure (see `StatCard`: one device per wrong fact).

            `ui-wrong` on a span inside, not on the paragraph: `.ui-stat-detail` comes later in
            `ui.css` at the same specificity, so on one element its grey won and the failure
            rendered as quietly as "none failed".
          */}
          <p className="ui-stat-detail">
            <span className={failed > 0 ? "ui-wrong" : undefined}>
              {failed > 0 ? `${failed} failed` : "none failed"}
              {errored > 0 ? ` · ${errored} could not run` : ""}
              {no_gate > 0 ? ` · ${no_gate} ungated` : ""}
            </span>
          </p>
        </>
      }
    />
  );
}

function DeliveredReading({ data }: { data: ProjectReadings | undefined }) {
  if (data === undefined) return <Absent label="Delivered" why="reading…" />;
  if (data.delivered.landed === 0) {
    return <Absent label="Delivered" why={`nothing landed in the last ${data.window_days} days`} />;
  }
  return (
    <StatCard
      label="Delivered"
      value={data.delivered.landed}
      detail="landed"
      bar={
        <p
          className="ui-stat-detail"
          title={
            data.delivered.median_minutes === null
              ? "None of them had a run to time from"
              : `${humanMinutes(data.delivered.median_minutes)} median, over ${data.delivered.timed} of ${data.delivered.landed}`
          }
        >
          {data.delivered.median_minutes === null
            ? "not timed"
            : `${humanMinutes(data.delivered.median_minutes)} median`}
        </p>
      }
    />
  );
}
