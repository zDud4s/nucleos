import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import type { ReactNode } from "react";
import { FeedEmbed } from "../app/FeedEmbed";
import { apiFetch } from "../data/client";
import { keys } from "../data/keys";
import { registerPrefetcher } from "../lib/prefetch";
import {
  isAggregateTimeout,
  useBudget,
  useProjects,
  useSystemHealth,
  type BudgetView,
  type HealthReadout,
  type ProjectSummary,
  type SubsystemReadout,
} from "../data/system";
import { DAEMON_NAME } from "../copy";
import { plural } from "../lib/plural";
import { useWaitingCount } from "../data/waiting";
import { ErrorNote, Meter, PageHeader, Panel, Skeleton, StaleNote, StatCard, Term, ceilingShare, usd, usePaletteGroup, useDelayedLoading } from "../ui";
import { usePageKeys } from "../project/pageKeys";

/**
 * The first screen: what needs you, whether the machine is well, and what it has spent.
 *
 * Home is a *reading*, not a console — nothing on this page mutates anything.
 * That is a deliberate constraint rather than an accident of what has been
 * built: the screen the app opens on is the one people look at while doing
 * something else, and a stop/start control on it would eventually be pressed by
 * someone who was looking at the state of five seconds ago. Every action lives
 * one click away, on the page that also shows you what you are acting on — and each
 * reading here is a link to that page, which navigates and mutates nothing.
 *
 * All four queries run at the fast cadence, because all four are answers to
 * "what is the machine doing right now".
 */
/** Hovering "Home" warms the two readings the cards are built from, under the keys their hooks read. */
registerPrefetcher("/", (qc) =>
  Promise.all([
    qc.prefetchQuery({
      queryKey: keys.projects.all,
      queryFn: () => apiFetch<ProjectSummary[]>("/projects"),
      staleTime: 5_000,
    }),
    qc.prefetchQuery({
      queryKey: keys.autopilot.budget,
      queryFn: () => apiFetch<BudgetView>("/autopilot/budget"),
      staleTime: 5_000,
    }),
  ]),
);

export function Home() {
  // #3/#4: the three places the machine is driven from, one key each. Home itself mutates nothing.
  const navigate = useNavigate();
  const go = (to: "/chats" | "/runs" | "/fleet") => () => void navigate({ to });
  usePaletteGroup({
    id: "home-actions",
    heading: "Quick actions",
    items: [
      { id: "home-chat", label: "New chat", match: "new chat conversation", shortcut: "N", run: go("/chats") },
      { id: "home-run", label: "New run", match: "new run start", shortcut: "R", run: go("/runs") },
      { id: "home-fleet", label: "Open fleet", match: "open fleet", shortcut: "F", run: go("/fleet") },
    ],
  });
  usePageKeys({ n: go("/chats"), r: go("/runs"), f: go("/fleet") });
  const projects = useProjects();
  const waiting = useWaitingCount();
  const budget = useBudget();
  const health = useSystemHealth();
  // `useWaitingCount` hands back only the number, which cannot tell "not asked yet" from "asked
  // and refused". Read the state of its query (same key) without mounting a second observer: an
  // observer with no queryFn would be a fetcher with nothing to fetch with. Home re-renders on
  // every change of that query because `useWaitingCount` above is subscribed to it.
  const queryClient = useQueryClient();
  const waitingState = queryClient.getQueryState<unknown>(keys.waiting.count);
  const waitingRead = {
    isError: waitingState?.status === "error",
    data: waitingState?.data,
    dataUpdatedAt: waitingState?.dataUpdatedAt ?? 0,
  };

  const roster = projects.data;
  const spend = budget.data;
  const subsystems = health.data?.subsystems;
  const healthy = subsystems?.filter((row) => row.status === "ok").length;

  const active = roster?.filter((project) => project.mode === "active").length;
  const shadow = roster?.filter((project) => project.mode === "shadow").length;
  // Summed rather than counted: `pending` is how many shadow decisions a project
  // is holding, and a project holding nine is not the same news as nine projects
  // holding one.
  const shadowDecisions = roster?.reduce((total, project) => total + project.pending, 0);

  // A failed poll over old data keeps the old figure on screen; say so, per card and once
  // under the header with the age of the oldest good read.
  const projectsStale = isStale(projects);
  const waitingStale = isStale(waitingRead);
  const budgetStale = isStale(budget);
  const healthStale = isStale(health);
  const staleReads = [
    projectsStale ? projects.dataUpdatedAt : null,
    waitingStale ? waitingRead.dataUpdatedAt : null,
    budgetStale ? budget.dataUpdatedAt : null,
    healthStale ? health.dataUpdatedAt : null,
  ].filter((at): at is number => at !== null);
  const oldestRead = staleReads.length === 0 ? null : Math.min(...staleReads);

  // One note with one Retry for every reading that failed with nothing to show, instead of the
  // same refusal repeated on each card. Cards with an older good read keep it and go stale.
  const failed = [
    projects.isError && projects.data === undefined ? "projects" : null,
    waitingRead.isError && waitingRead.data === undefined ? "the waiting queue" : null,
    budget.isError && budget.data === undefined ? "spend" : null,
    health.isError && health.data === undefined ? "subsystem health" : null,
  ].filter((name): name is string => name !== null);
  const retryAll = () => {
    void projects.refetch();
    void budget.refetch();
    void health.refetch();
    void queryClient.invalidateQueries({ queryKey: keys.waiting.count });
  };

  const notHealthy = subsystems?.filter(
    (row) => row.status === "down" || row.status === "degraded",
  ).length;
  const notConfigured = subsystems?.filter((row) => row.status === "disabled").length;
  const faulty = wrongClause(health.data) !== null;
  // Nothing has answered yet: hold the grid's shape with card-shaped blocks instead of four
  // cards of em dashes. As soon as any one read lands (or fails) the real cards take over, and
  // each still says "not read" for itself.
  const waitingPending = waitingState?.data === undefined && !waitingRead.isError;
  const firstRead = projects.isPending && budget.isPending && health.isPending && waitingPending;

  return (
    <>
      <PageHeader title="Home" headline={headline(roster, waiting, spend, health.data)} />
      {oldestRead !== null && <StaleNote dataUpdatedAt={oldestRead} />}
      {failed.length > 0 && (
        <ErrorNote onRetry={retryAll}>
          {`Could not read ${failed.join(", ")}: the ${DAEMON_NAME} may be stopped.`}
        </ErrorNote>
      )}

      {/*
        Three tiers, always the same three. What can need you today leads, large: the queue that
        holds your decisions and whether the machine under it is well. The two autopilot
        readings are standing readings and sit quieter beneath. Spend is a ceiling, so it is a
        labelled meter row rather than a fourth figure. Nothing recedes when everything is well,
        and that is a decision rather than an omission: a card that appeared only when something
        was wrong would teach the reader that an absent card is an absent fact. What was lying
        here was the headline; the cards were already right.

        A conditional card would also change the page's shape under the eyes of somebody halfway
        down it, which is the invariant `project/ModeState.tsx:31-34` already defends for a
        project page.
      */}
      {firstRead ? (
        // The same two tiers as the real grid (lead pair, quiet pair, spend row), so nothing moves.
        <div className="app-home-stats" role="status" aria-busy="true">
          <span className="sr-only">Loading your readings</span>
          <div className="app-home-lead" aria-hidden="true">
            <Cell stale={false} pending loading="Loading waiting on you">{null}</Cell>
            <Cell stale={false} pending loading="Loading subsystem health">{null}</Cell>
          </div>
          <div className="app-home-quiet" aria-hidden="true">
            <Cell stale={false} pending loading="Loading projects">{null}</Cell>
            <Cell stale={false} pending loading="Loading shadow decisions">{null}</Cell>
          </div>
        </div>
      ) : (
      <div className="app-home-stats">
        <div className="app-home-lead">
          <Cell stale={waitingStale} pending={waitingPending} loading="Loading waiting on you">
            <StatCard
              label="Waiting on you"
              value={waiting}
              to="/waiting"
              unread={UNREAD}
              // What the number IS, and what to do about it. With decisions held, the line asks for
              // the answer in the awaiting tone (words carry it, so colour is never the only signal).
              detail={
                waiting === undefined ? undefined : waiting === 0 ? (
                  "nothing waiting on you"
                ) : (
                  <span
                    style={{
                      color: "var(--tone-awaiting-fg)",
                      background: "var(--tone-awaiting-bg)",
                      border: "1px solid var(--tone-awaiting-border)",
                      borderRadius: "var(--radius-sm)",
                      padding: "0 var(--space-2)",
                    }}
                  >
                    {`${String(waiting)} ${waiting === 1 ? "decision needs" : "decisions need"} your answer`}
                  </span>
                )
              }
            />
          </Cell>
          {/*
            Whether the machine under the autopilot is well. The count is Home's own sentence and
            not System's: System writes a headline for the whole page, this is one card's detail,
            and the names of what is wrong are already in the headline above.
          */}
          <Cell stale={healthStale} wrong={faulty} pending={health.isPending} loading="Loading subsystem health">
            <StatCard
              label="Subsystems healthy"
              value={
                subsystems === undefined || healthy === undefined
                  ? undefined
                  : `${healthy}/${subsystems.length}`
              }
              to="/system"
              unread={UNREAD}
              /* One device for one piece of news: the clause that is wrong wears the tone and the
                 figure stays the figure. See the note under `.ui-stat-detail` in `ui.css`. */
              detail={
                subsystems === undefined ? undefined : (
                  <HealthDetail
                    readout={health.data}
                    total={subsystems.length}
                    notHealthy={notHealthy ?? 0}
                    notConfigured={notConfigured ?? 0}
                  />
                )
              }
            />
          </Cell>
        </div>

        <div className="app-home-quiet">
          <Cell stale={projectsStale} pending={projects.isPending} loading="Loading projects">
            <StatCard
              label="Projects"
              value={roster?.length}
              to="/projects"
              unread={UNREAD}
              detail={
                active === undefined || shadow === undefined
                  ? undefined
                  : `${active} active · ${shadow} shadow`
              }
            />
          </Cell>
          <Cell stale={projectsStale} pending={projects.isPending} loading="Loading shadow decisions">
            <StatCard
              label="Shadow decisions pending"
              value={shadowDecisions}
              to="/autopilot"
              unread={UNREAD}
              detail={
                <>
                  what the autopilot would have done in <Term term="shadow">shadow</Term>
                </>
              }
            />
          </Cell>
        </div>

      </div>
      )}

      {/* What has actually happened, which is the question the figures above raise
          and none of them answers. Five lines, not the cockpit's ten: this is the last
          block of the first screen, not a feed reader. */}
      <div className="app-home-body">
        <FeedEmbed lines={8} />
        <div className="app-home-side">
          <Cell stale={budgetStale}>
            <SpendRow spend={spend} read={budget} />
          </Cell>
          <SubsystemsCard subsystems={subsystems} pending={health.isPending} />
          <ProjectsCard roster={roster} pending={projects.isPending} />
        </div>
      </div>
    </>
  );
}

/** The word a subsystem row ends in. Words, not colour alone: the dot only repeats it. */
const STATUS_WORD: Record<SubsystemReadout["status"], string> = {
  ok: "ok",
  degraded: "degraded",
  down: "down",
  disabled: "off",
};

/** One line per subsystem: the worst first, so a fault is never below the fold of the card. */
function SubsystemsCard({
  subsystems,
  pending,
}: {
  subsystems: SubsystemReadout[] | undefined;
  pending: boolean;
}) {
  const showSkeleton = useDelayedLoading(pending && subsystems === undefined);
  const order = { down: 0, degraded: 1, ok: 2, disabled: 3 } as const;
  // Only what is not well is listed; the healthy ones are one count, which is the signal anyway.
  const rows = [...(subsystems ?? [])]
    .filter((row) => row.status !== "ok")
    .sort((a, b) => order[a.status] - order[b.status]);
  const okCount = (subsystems ?? []).length - rows.length;
  return (
    <Panel
      title="Subsystems"
      aside={
        <Link className="ap-link" to="/system">
          Inspect
        </Link>
      }
    >
      {subsystems === undefined ? (
        showSkeleton ? <Skeleton label="Loading subsystems" variant="row" count={4} /> : null
      ) : (
        <ul className="app-home-list" aria-label="Subsystems">
          {rows.map((row, i) => (
            <li key={row.name} className="app-home-li ui-enter" style={{ ["--i" as string]: i }}>
              <span className="app-home-dot" data-status={row.status} aria-hidden="true" />
              <span className="app-home-li-name">{displayName(row.name)}</span>
              <span className="app-home-li-val" data-status={row.status}>
                {STATUS_WORD[row.status]}
              </span>
            </li>
          ))}
          {okCount > 0 && (
            <li className="app-home-li ui-enter" style={{ ["--i" as string]: rows.length }}>
              <span className="app-home-dot" data-status="ok" aria-hidden="true" />
              <span className="app-home-li-name">healthy</span>
              <span className="app-home-li-val">{okCount}</span>
            </li>
          )}
        </ul>
      )}
    </Panel>
  );
}

/** The projects, with how many shadow decisions each holds. */
function ProjectsCard({
  roster,
  pending,
}: {
  roster: ProjectSummary[] | undefined;
  pending: boolean;
}) {
  const showSkeleton = useDelayedLoading(pending && roster === undefined);
  return (
    <Panel
      title="Projects"
      aside={
        <Link className="ap-link" to="/projects">
          All
        </Link>
      }
    >
      {roster === undefined ? (
        showSkeleton ? <Skeleton label="Loading project list" variant="row" count={3} /> : null
      ) : (
        <ul className="app-home-list" aria-label="Projects">
          {roster.map((project, i) => (
            <li key={project.project_id} className="app-home-li ui-enter" style={{ ["--i" as string]: i }}>
              <span className="app-home-dot" data-mode={project.mode} aria-hidden="true" />
              <span className="app-home-li-name">{project.project_id}</span>
              <span className="app-home-li-val">{project.mode}</span>
            </li>
          ))}
        </ul>
      )}
    </Panel>
  );
}

/** A failed poll that still holds an earlier good read: the figure on screen is old. */
function isStale(read: { isError: boolean; data: unknown }): boolean {
  return read.isError && read.data !== undefined;
}

/**
 * Why a figure is missing once its card is drawn for real: the read failed. A read that has not
 * answered yet never gets here, `Cell` holds a `Skeleton` for it instead of a dash and "reading…".
 */
const UNREAD = "could not read";

/**
 * One grid cell. Stale data gets `.ui-stale` (a dashed edge, never dimmed text) and a fault
 * gets a red edge on top of the glyph and the words, so colour is never the only signal.
 *
 * A card whose read has not answered yet is held by a `Skeleton` of the tier's height (see
 * `.app-home-cell .ui-skeleton` in `app.css`), so the grid keeps its shape when the figure lands.
 */
function Cell({
  stale,
  wrong = false,
  pending = false,
  loading,
  children,
}: {
  stale: boolean;
  wrong?: boolean;
  pending?: boolean;
  loading?: string;
  children: ReactNode;
}) {
  const classes = ["app-home-cell"];
  if (stale) classes.push("ui-stale");
  if (wrong) classes.push("app-home-cell-wrong");
  return (
    <div className={classes.join(" ")}>
      {pending && loading !== undefined ? <Skeleton label={loading} /> : children}
    </div>
  );
}

/**
 * The health card's line. Counts only: which subsystems are down is the headline's job and
 * `/system`'s, and a subsystem nobody configured is counted apart because it is not a fault.
 */
function HealthDetail({
  readout,
  total,
  notHealthy,
  notConfigured,
}: {
  readout: HealthReadout | undefined;
  total: number;
  notHealthy: number;
  notConfigured: number;
}) {
  const apart = notConfigured > 0 ? ` · ${String(notConfigured)} not configured` : "";
  if (readout !== undefined && isAggregateTimeout(readout)) {
    return (
      <span className="ui-wrong">
        <span aria-hidden="true">{"⚠︎"} </span>
        the health readout timed out
      </span>
    );
  }
  if (notHealthy === 0) {
    return <>{`all configured subsystems healthy${apart}`}</>;
  }
  return (
    <>
      <span className="ui-wrong">
        <span aria-hidden="true">{"⚠︎"} </span>
        {`${String(notHealthy)} of ${String(total)} not healthy`}
      </span>
      {apart}
    </>
  );
}

/**
 * Spend, as a labelled meter row. The ceiling is the news, so the bar is the figure: `Meter`
 * escalates by itself at 80% and 100% and writes the percentage beside the bar.
 */
function SpendRow({
  spend,
  read,
}: {
  spend: BudgetView | undefined;
  read: { isError: boolean; isPending: boolean };
}) {
  return (
    <Link to="/system" className="app-home-spend">
      {spend === undefined ? (
        read.isPending ? (
          <Skeleton label="Loading spend" />
        ) : (
          <span className="app-home-spend-unread">
            <span className="app-home-spend-title">Spend</span>
            <span aria-hidden="true">—</span>
            {UNREAD}
          </span>
        )
      ) : (
        <Meter
          label={`Spend · ${spend.period}`}
          value={spend.window_spend_usd}
          ceiling={spend.limit_usd}
          tone="quantity"
          format={usd}
        />
      )}
    </Link>
  );
}

/**
 * One derived sentence about the state of the machine — the worst thing first.
 *
 * Not a description of the page: the title already says what this is. This is the
 * line that changes, and it is the reason the shell can be glanced at rather than
 * read. Which is why the order it picks in is a ladder and not a preference:
 *
 *   1. the worst live fact about the machine — a subsystem down, or degraded;
 *   2. a ceiling holding autonomous work, or about to;
 *   3. the modes the projects are in.
 *
 * A subsystem being down outranks a ceiling holding work because one says the
 * machine is broken and the other says it is being restrained, and both outrank a
 * count of who is acting, which is only news while nothing is wrong.
 *
 * The wrong-fact clause is a **link**, and that is the substance of it rather than
 * decoration. `/system` is where the answer to *which one, and why* is kept, so a
 * sentence that names a problem and then goes nowhere leaves the reader to carry
 * the fact across the window by hand — and a reader who has had to do that twice
 * stops reading the sentence. Naming a problem with no door to it is the exact
 * failure this page is being repaired for.
 *
 * `ReactNode` and not `string` because of that link; this is the only headline in
 * the app that is not a string.
 */
function headline(
  roster: ProjectSummary[] | undefined,
  waiting: number | undefined,
  spend: BudgetView | undefined,
  health: HealthReadout | undefined,
): ReactNode {
  const tail =
    waiting === undefined
      ? ""
      : waiting === 0
        ? "; nothing waiting on you"
        : `; ${String(waiting)} waiting on you`;

  // The worst live fact leads, and it is a door. A subsystem being down outranks a ceiling
  // holding work: one says the machine is broken, the other says it is being restrained.
  const wrong = wrongClause(health);
  if (wrong !== null) {
    return (
      <>
        {/* The clause is red and the tail is not: "; 2 waiting on you" is the queue doing its
            job, not a fault, and colouring it with the fault would make the page report two
            problems where there is one. The door keeps the clause's colour rather than the
            accent — see `.ui-wrong-door` in `ui.css` for why that cannot be a utility. */}
        <span className="ui-wrong">
          <Link to="/system" className="ui-wrong-door">
            {wrong}
          </Link>
        </span>
        {tail}
      </>
    );
  }

  if (spend?.paused === true) {
    return `autonomous work is held: ${spend.reason ?? "a ceiling is holding it"}`;
  }

  // Before the pause, not after: a ceiling that is about to hold work is the moment to say so.
  const standing =
    spend === undefined || spend.limit_usd === null || spend.limit_usd <= 0
      ? "under"
      : ceilingShare(spend.window_spend_usd, spend.limit_usd);
  const nearing =
    standing === "near"
      ? "spend is near its ceiling"
      : standing === "over"
        ? "spend is at its ceiling"
        : null;

  if (roster === undefined) return nearing === null ? undefined : `${nearing}${tail}`;

  const activeCount = roster.filter((project) => project.mode === "active").length;
  const shadowCount = roster.filter((project) => project.mode === "shadow").length;

  const modes =
    activeCount === 0 && shadowCount === 0
      ? "the autopilot is off in every project"
      : `${activeCount} acting, ${shadowCount} in shadow`;

  const lead = nearing === null ? modes : `${nearing}; ${modes}`;
  if (waiting === undefined) return lead;
  return `${lead}${tail}`;
}

/**
 * What a subsystem is called to a person. The readout's names are identifiers
 * (`browser_sidecar`); the sidecar suffix is plumbing and the underscores are not words.
 */
function displayName(name: string): string {
  return name.replace(/_sidecar$/, "").replace(/_/g, " ");
}

/**
 * The worst live fact about the machine, or nothing when there is none.
 *
 * `down` before `degraded`, both named, and the down ones named BY NAME: "1 subsystem down"
 * sends somebody to /system to find out which, and the answer is three words long. `disabled`
 * is deliberately absent — a subsystem nobody configured is not a fault, which is the same
 * rule `wantsAttention` already follows for the rail's dot.
 */
function wrongClause(readout: HealthReadout | undefined): string | null {
  if (readout === undefined) return null;
  if (isAggregateTimeout(readout))
    return "the health readout timed out before it measured anything";
  const down: SubsystemReadout[] = readout.subsystems.filter((row) => row.status === "down");
  const degraded: SubsystemReadout[] = readout.subsystems.filter(
    (row) => row.status === "degraded",
  );
  if (down.length === 0 && degraded.length === 0) return null;
  const parts: string[] = [];
  if (down.length > 0) {
    const named = down.map((row) => displayName(row.name)).join(", ");
    parts.push(`${plural(down.length, "subsystem")} down (${named})`);
  }
  if (degraded.length > 0) parts.push(`${String(degraded.length)} degraded`);
  return parts.join(", ");
}
