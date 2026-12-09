import type { ReactNode } from "react";
import { Link } from "@tanstack/react-router";
import type { MergeSide, MergeSuggestion } from "../../data/contacts";
import type { WheelRequest } from "../../data/browser";
import {
  decisionFamily,
  decisionTree,
  useAutoHandledDecisions,
  useOwnerDecisions,
  type OwnerDecision,
} from "../../data/owner-decisions";
import type { Proposal } from "../../data/system";
import { parseActionPayload } from "../../data/teams";
import {
  countWaitingDecisions,
  useActionApprovals,
  useContactMerges,
  useExclusionRequests,
  useOpenTeamActions,
  useRecruitProposals,
  useTeamActionProposals,
  useVcsRequests,
  useVcsWaiting,
  useWheelRequests,
  type VcsRequestSummary,
} from "../../data/waiting";
import { RelativeTime } from "../../ui";
import { type Reading, reading } from "./reading";
import { QUEUES, type QueueText } from "./shared";
import { WheelRequestSection } from "./WheelRequests";
import { ActionApprovalSection } from "./ActionApprovals";
import { TeamActionSection } from "./TeamActions";
import { RecruitmentSection } from "./Recruitment";
import { ContactMergeSection } from "./ContactMerges";
import { DecisionsSection } from "./Decisions";
import { ExclusionRequestSection } from "./ExclusionRequests";
import { GitQueuePanel } from "./GitQueue";

/* ---------------------------------------------------------- compact rows -- */

/**
 * How many items a queue shows on `/waiting`. The rest are one click away on `/waiting/$queue`,
 * so the overview has a fixed height whatever piles up, and the git queue is never under a
 * screen of decisions.
 */
export const WAITING_CAP = 3;

/**
 * One waiting item as a single line, whatever its queue.
 *
 * The same fields drive the overview's lines and the queue page's filters: `group` is the tree or
 * project the item belongs to, `kind` its sort within the queue, `at` when it started waiting.
 */
export interface CompactRow {
  id: string;
  label: string;
  value: string;
  at: string;
  group: string | null;
  kind: string;
  /** Asks for a decision now, where the queue also holds rows that are only to be read. */
  urgent?: boolean;
}

function text(raw: unknown): string | null {
  return typeof raw === "string" && raw.trim() !== "" ? raw.trim() : null;
}

function firstLine(raw: string, max = 90): string {
  const line = raw.trim().split("\n", 1)[0] ?? "";
  return line.length > max ? `${line.slice(0, max - 1)}…` : line;
}

function sideName(side: MergeSide): string {
  return side.display_name ?? side.addresses[0] ?? `contact ${side.contact_id}`;
}

function readJson(raw: string | null): Record<string, unknown> {
  if (raw === null || raw.trim() === "") return {};
  return parseActionPayload(raw) ?? {};
}

export function wheelRow(row: WheelRequest): CompactRow {
  return {
    id: String(row.proposal_id),
    label: row.final_url || row.requested_url,
    value: row.profile_id,
    at: row.opened_at,
    group: row.project_id,
    kind: row.shell_eligible ? "shell" : "window",
  };
}

export function approvalRow(row: Proposal): CompactRow {
  return {
    id: String(row.id),
    label: row.tool_name ?? row.kind,
    value: row.run_id !== null ? `run ${row.run_id}` : (row.project_id ?? ""),
    at: row.created_at,
    group: row.project_id,
    kind: row.tool_name ?? row.kind,
  };
}

export function teamActionRow(row: Proposal): CompactRow {
  return {
    id: String(row.id),
    label: row.tool_name ?? row.kind,
    value: row.team_name ?? row.project_id ?? "",
    at: row.created_at,
    group: row.project_id,
    kind: row.tool_name ?? row.kind,
  };
}

export function recruitRow(row: Proposal): CompactRow {
  const payload = readJson(row.tool_input);
  const name = text(payload.name);
  const speciality = text(payload.speciality);
  return {
    id: String(row.id),
    label: name ?? speciality ?? `recruit #${row.id}`,
    value: (name !== null ? speciality : null) ?? row.team_name ?? "",
    at: row.created_at,
    group: row.project_id,
    kind: text(payload.area) ?? "recruit",
  };
}

export function mergeRow(row: MergeSuggestion): CompactRow {
  return {
    id: String(row.proposal_id),
    label: `${sideName(row.keep)} + ${sideName(row.absorb)}`,
    value: `#${row.proposal_id}`,
    at: row.created_at,
    group: null,
    kind: "merge",
  };
}

export function exclusionRow(row: Proposal): CompactRow {
  const payload = readJson(row.tool_input);
  const low = typeof payload.job_low === "number" ? payload.job_low : null;
  const high = typeof payload.job_high === "number" ? payload.job_high : null;
  return {
    id: String(row.id),
    label: low === null || high === null ? `request #${row.id}` : `jobs ${low} and ${high}`,
    value: row.project_id ?? "",
    at: row.created_at,
    group: row.project_id,
    kind: "exclusion",
  };
}

export function decisionRow(row: OwnerDecision): CompactRow {
  const tree = decisionTree(row);
  return {
    id: row.id,
    label: firstLine(row.question) || row.id,
    value: row.subject_title ?? tree,
    at: row.at,
    group: tree,
    kind: decisionFamily(row),
  };
}

export function gitRow(row: VcsRequestSummary): CompactRow {
  return {
    id: String(row.id),
    label: `${row.op} #${row.id}`,
    value: row.status,
    at: row.created_at,
    group: row.project_id,
    kind: row.op,
    urgent: row.status === "awaiting_owner",
  };
}

/** Urgent first, then the oldest: what has waited longest is what is most owed. */
export function byUrgency(a: CompactRow, b: CompactRow): number {
  const urgent = Number(b.urgent === true) - Number(a.urgent === true);
  if (urgent !== 0) return urgent;
  const at = (Date.parse(a.at) || 0) - (Date.parse(b.at) || 0);
  return at !== 0 ? at : a.id.localeCompare(b.id);
}

/* ------------------------------------------------------- compact section -- */

/**
 * A queue on `/waiting`: its title and total, the first `WAITING_CAP` items one line each, and a
 * way to the full queue. Everything a decision needs is on the queue page; this only says what
 * is there.
 */
export function CompactSection({
  queueKey,
  queue,
  view,
  rows,
  project,
}: {
  queueKey: string;
  queue: QueueText;
  view: Reading<unknown>;
  rows: CompactRow[];
  project: string | undefined;
}) {
  const shown = [...rows].sort(byUrgency).slice(0, WAITING_CAP);
  const search = project === undefined ? {} : { project };
  const to = "/waiting/$queue";
  const params = { queue: queueKey };
  const headingId = `${queue.id}-heading`;
  return (
    <section className="waiting-compact" id={queue.id} aria-labelledby={headingId}>
      <h2 className="waiting-compact-head" id={headingId}>
        <Link className="waiting-compact-title" to={to} params={params} search={search} title={queue.title}>
          <span className="waiting-compact-count">{rows.length}</span> {queue.title}
        </Link>
        {view.error === null ? null : (
          <span className="waiting-compact-note" title="The last read failed; open the queue to retry.">
            {view.rows === undefined ? "Not read" : "Stale"}
          </span>
        )}
      </h2>
      <ul className="waiting-compact-list" aria-label={queue.title}>
        {shown.map((row) => (
          <li className="waiting-compact-row" key={row.id}>
            <span className="waiting-compact-label" title={row.label}>
              {row.label}
            </span>
            <span className="waiting-compact-value">{row.value}</span>
            <RelativeTime at={row.at} />
            <Link
              className="waiting-compact-open"
              to={to}
              params={params}
              search={search}
              aria-label={`Open ${row.label}`}
            >
              Open
            </Link>
          </li>
        ))}
      </ul>
      <Link className="waiting-compact-all" to={to} params={params} search={search}>
        View all
      </Link>
    </section>
  );
}

/* ------------------------------------------------------------ the queues -- */

/** A queue's address in `/waiting/$queue`: the `QUEUES` key. */
export type QueueKey = keyof typeof QUEUES;

export function isQueueKey(raw: string | undefined): raw is QueueKey {
  return raw !== undefined && Object.prototype.hasOwnProperty.call(QUEUES, raw);
}

/**
 * One queue, read once and shown two ways: as lines on `/waiting`, and in full on its own page.
 *
 * `rows` is what is waiting, one compact line each; `undefined` means not answered yet, which is
 * neither filled nor quiet. `render` draws the queue's own section with only the rows `keep`
 * lets through, so the queue page's filters narrow the existing cards instead of a copy of them.
 */
export interface WaitingQueueView {
  key: QueueKey;
  queue: QueueText;
  view: Reading<unknown>;
  rows: CompactRow[] | undefined;
  render: (keep?: (row: CompactRow) => boolean) => ReactNode;
}

/**
 * One project's share of a queue.
 *
 * A row whose shape carries no `project_id` is dropped and not kept: a contact merge is not
 * about a project, and showing it under a heading that says otherwise would be a wrong claim
 * rather than a generous one. The narrowing note says what is being left out.
 */
function onlyProject<T>(view: Reading<T>, projectId: string | undefined): Reading<T> {
  if (projectId === undefined || view.rows === undefined) return view;
  const rows = view.rows.filter((row) => (row as { project_id?: string | null }).project_id === projectId);
  return { ...view, rows };
}

function narrow<T>(view: Reading<T>, adapt: (row: T) => CompactRow, keep?: (row: CompactRow) => boolean): Reading<T> {
  if (keep === undefined || view.rows === undefined) return view;
  return { ...view, rows: view.rows.filter((row) => keep(adapt(row))) };
}

/**
 * Every queue, in the design's order, narrowed to `?project=` when it is set.
 *
 * Every section here asks for a decision. Records of what the night already settled live on the
 * Autopilot page; a queue that mixes things to decide with things to read is a queue whose count
 * nobody trusts.
 */
export function useWaitingQueues(project: string | undefined): {
  queues: WaitingQueueView[];
  decisions: number | undefined;
} {
  const wheel = onlyProject(reading(useWheelRequests()), project);
  const approvals = onlyProject(reading(useActionApprovals()), project);
  const teamActions = onlyProject(reading(useTeamActionProposals()), project);
  const recruits = onlyProject(reading(useRecruitProposals()), project);
  // A lookup and not a section: `openActions` answers a question about a row that is already
  // on screen, so narrowing it would only hide the answer.
  const openActions = useOpenTeamActions();
  const merges = onlyProject(reading(useContactMerges()), project);
  const exclusions = onlyProject(reading(useExclusionRequests()), project);
  const vcs = onlyProject(reading(useVcsRequests()), project);
  const vcsWaiting = onlyProject(reading(useVcsWaiting()), project);
  // Not narrowed by project: a decision belongs to a spec or a tree, and carries no project id.
  const ownerDecisions = reading(useOwnerDecisions());
  const handledDecisions = useAutoHandledDecisions();

  const decisions = countWaitingDecisions({
    wheel: wheel.rows,
    approvals: approvals.rows,
    teamActions: teamActions.rows,
    recruits: recruits.rows,
    merges: merges.rows,
    exclusions: exclusions.rows,
    git: vcsWaiting.rows,
  });

  const queues: WaitingQueueView[] = [
    {
      key: "wheel",
      queue: QUEUES.wheel,
      view: wheel,
      rows: wheel.rows?.map(wheelRow),
      render: (keep) => <WheelRequestSection view={narrow(wheel, wheelRow, keep)} />,
    },
    {
      key: "approvals",
      queue: QUEUES.approvals,
      view: approvals,
      rows: approvals.rows?.map(approvalRow),
      render: (keep) => <ActionApprovalSection view={narrow(approvals, approvalRow, keep)} />,
    },
    {
      key: "teamActions",
      queue: QUEUES.teamActions,
      view: teamActions,
      rows: teamActions.rows?.map(teamActionRow),
      render: (keep) => (
        <TeamActionSection view={narrow(teamActions, teamActionRow, keep)} executing={openActions.data} />
      ),
    },
    {
      key: "recruits",
      queue: QUEUES.recruits,
      view: recruits,
      rows: recruits.rows?.map(recruitRow),
      render: (keep) => <RecruitmentSection view={narrow(recruits, recruitRow, keep)} />,
    },
    {
      key: "merges",
      queue: QUEUES.merges,
      view: merges,
      rows: merges.rows?.map(mergeRow),
      render: (keep) => <ContactMergeSection view={narrow(merges, mergeRow, keep)} />,
    },
    {
      key: "exclusions",
      queue: QUEUES.exclusions,
      view: exclusions,
      rows: exclusions.rows?.map(exclusionRow),
      render: (keep) => <ExclusionRequestSection view={narrow(exclusions, exclusionRow, keep)} />,
    },
    {
      key: "decisions",
      queue: QUEUES.decisions,
      view: ownerDecisions,
      rows: ownerDecisions.rows?.filter((d) => d.status === "open").map(decisionRow),
      render: (keep) => (
        <DecisionsSection view={narrow(ownerDecisions, decisionRow, keep)} handled={handledDecisions.data ?? []} />
      ),
    },
    {
      key: "git",
      queue: QUEUES.git,
      view: vcsWaiting,
      rows: vcsWaiting.rows?.map(gitRow),
      render: (keep) => (
        <GitQueuePanel history={narrow(vcs, gitRow, keep)} waiting={narrow(vcsWaiting, gitRow, keep)} />
      ),
    },
  ];

  return { queues, decisions };
}
