import { useState } from "react";
import { Link } from "@tanstack/react-router";
import { DAEMON_NAME } from "../copy";
import { apiFetch, isApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import { registerPrefetcher } from "../lib/prefetch";
import { NewDepartment, POWER_LABEL } from "../team/Charter";
import { RosterMatrix, headcountOf, specialistsOf } from "../team/RosterMatrix";
import {
  GRANTABLE_ACTIONS,
  teamRunIsAlive,
  useOpenTeamActions,
  useTeamRun,
  useTeams,
  useTeamRuns,
  useTeamTriggers,
  type TeamAction,
  type TeamGrant,
  type TeamRun,
  type TeamTrigger,
  type TeamView,
} from "../data/teams";
import {
  Button,
  ErrorNote,
  Meter,
  Modal,
  PageHeader,
  readState,
  RefusalNote,
  RelativeTime,
  Skeleton,
  Sparkline,
  StaleNote,
  StateBadge,
  StateView,
  Table,
  Td,
  Th,
  Tip,
  usd,
  useDelayedLoading,
  usePaletteGroup,
} from "../ui";
import { usePageKeys } from "../project/pageKeys";
import "./teams.css";

/** Hovering "Teams" in the sidebar warms the departments list under the key `useTeams` reads. */
registerPrefetcher("/teams", (qc) =>
  qc.prefetchQuery({ queryKey: keys.teams.list, queryFn: () => apiFetch<TeamView[]>("/teams"), staleTime: 5_000 }),
);
import { plural, pluralWord } from "../lib/plural";

const NEW_TEAM_FORM = "new-team-form";
const CREATE_WHY = "new-team-why";

/**
 * Teams — the console. `/teams` and nothing else; `/teams/$teamId` is the bench
 * (`team/Bench.tsx`) and is a whole page rather than a panel added below this
 * one.
 *
 * The page this replaced served both routes at once in the `Council` pattern
 * and stacked six panels, three forms and two copies of the same eleven-field
 * editor — the editor opened before you could see which departments existed.
 * The split is the whole design: this altitude answers *what is there and how
 * is it doing*, and the bench answers *what do I do about this one*.
 *
 * **A strip and a table, and not a gallery of cards.** The first shape this
 * took was one card per department, and it failed for a reason only visible on
 * screen: a card carried a `work in flight` block only when that department had
 * work in flight, so every section below it — occupancy, ceilings, pulse — sat
 * at a different height in every card. Six cards side by side became six
 * documents to read one at a time rather than one thing to scan across, which
 * is the opposite of what a console is for. A table cannot have that defect:
 * the columns line up because they are columns.
 *
 * So the live work, which is what made the heights unequal, is lifted out into
 * a strip above the table — where it also belongs, because "what is running
 * right now" is a question about the whole organisation and never about one
 * department at a time. It appears only when something is running.
 *
 * **One shape per class of thing.** The cards drew a specialist's name, a
 * per-task ceiling, a granted power, a department's state and an armed routine
 * as five near-identical bordered pills, so no pill could be told from another
 * without reading it. Now: a filled `Badge` is a state and nothing else; a pill
 * outline is a person (`ui-who`, on the bench); a ceiling is plain tabular text
 * (`ui-limit`); a power is a mark plus a word; a routine is a diamond.
 *
 * Three readings this page deliberately does not draw, each because the daemon
 * does not answer it:
 *
 * - **Money per department.** There is none. `teams.budget_usd` is the ceiling
 *   of ONE task (`core/src/team.rs:2078` compares it against
 *   `spend_of(run.id)`), plus an equal one over a chain of tasks
 *   (`spend_of_tree`, `team.rs:2138`). Nothing accumulates per department over
 *   time, and the machine's own spend is already permanent in the sidebar.
 * - **An exact count of what is waiting.** `GET /team-actions` answers `pending`
 *   AND `working` (`team.rs:3570`), while the ceiling counts only `pending` with
 *   an undecided proposal (`open_actions_of`, `team.rs:1764`). Anything counted
 *   here is an upper bound, so the word is "waiting" and never "exactly N".
 * - **A time axis.** `GET /team-runs` is a hard `LIMIT 100` across every
 *   department with no paging, so every pulse says how many runs it is drawn
 *   from and never how many days.
 *
 * The matrix costs nothing extra: `GET /teams` already returns every department
 * with its roster and its grants (`list_teams`, `team.rs:445-462`).
 */
export function Teams() {
  const teams = useTeams();
  const runs = useTeamRuns();
  const triggers = useTeamTriggers();
  const actions = useOpenTeamActions();
  const [creating, setCreating] = useState(false);
  const [formState, setFormState] = useState({ canSubmit: false, busy: false });
  const showSkeleton = useDelayedLoading(teams.data === undefined && !teams.isError);

  const rows = teams.data ?? [];
  const allRuns = runs.data ?? [];
  const allTriggers = triggers.data ?? [];
  const openActions = actions.data ?? [];
  const stale = teams.isError && teams.data !== undefined;
  // Tasks, routines and decisions are separate reads. While one has not answered (or failed), a
  // figure drawn from it is "?" and never 0, and "idle" is never claimed on its behalf.
  const runsKnown = runs.data !== undefined;
  const actionsKnown = actions.data !== undefined;
  const readFailed = runs.isError || triggers.isError || actions.isError;

  // #3/#4: the palette's "New team" and the key it prints.
  const openCreate = () => setCreating(true);
  usePaletteGroup({
    id: "teams-actions",
    heading: "Quick actions",
    items: [{ id: "teams-new", label: "New team", match: "new team create", shortcut: "N", run: openCreate }],
  });
  usePageKeys({ n: openCreate }, !creating);

  return (
    <>
      <PageHeader
        title="Teams"
        headline={headlineFor(rows, allRuns, openActions, teams.data !== undefined, runsKnown && actionsKnown)}
        actions={
          <Tip tip="Charter a new team" shortcut="N">
            {({ tipId }) => (
              <Button
                variant="approve"
                intent="create"
                onClick={() => setCreating(true)}
                aria-haspopup="dialog"
                aria-describedby={tipId}
              >
                New team
              </Button>
            )}
          </Tip>
        }
      />

      {stale && <StaleNote dataUpdatedAt={teams.dataUpdatedAt} />}
      {teams.isError && teams.data === undefined && (
        <ListError error={teams.error} onRetry={() => void teams.refetch()} />
      )}
      {readFailed && teams.data !== undefined && (
        <ErrorNote
          onRetry={() => {
            void runs.refetch();
            void triggers.refetch();
            void actions.refetch();
          }}
        >
          Could not read the tasks, routines or decisions, so figures marked "?" are unknown and the
          others may be incomplete.
        </ErrorNote>
      )}

      {/* A dialog over the page rather than a panel above the list: the eleven-field form
          used to shove a list nobody had read yet down the screen. Creating navigates to
          the new team's bench, which unmounts this page and with it the dialog. */}
      <Modal
        open={creating}
        onOpenChange={setCreating}
        title="New team"
        size="md"
        footer={
          <>
            {/* Why the button below is unavailable, said where the eye already is. */}
            {!formState.canSubmit && (
              <p className="teams-foot-why" id={CREATE_WHY}>
                Name the team, say what it is for and choose a director to continue.
              </p>
            )}
            <Button onClick={() => setCreating(false)}>Cancel</Button>
            <Button
              type="submit"
              form={NEW_TEAM_FORM}
              intent="create"
              aria-describedby={formState.canSubmit ? undefined : CREATE_WHY}
              disabled={!formState.canSubmit || formState.busy}
            >
              {formState.busy ? "Creating…" : "Create team"}
            </Button>
          </>
        }
      >
        {/* The very form the Charter tab is, minus the drift guard — there is
            nothing to have drifted from yet. One editor, one place. Its submit
            lives in the footer (`form=` points back at it), so it stays put while
            the body scrolls; errors and refusals stay in the body. */}
        <NewDepartment dialog={{ formId: NEW_TEAM_FORM, onState: setFormState }} />
      </Modal>

      {teams.data === undefined ? (
        // Still reading, or the read failed (the error is drawn above): never "No team yet",
        // which would say the teams are gone about a read that has not finished.
        teams.isError || !showSkeleton ? null : <Skeleton label="Loading the teams" variant="row" count={4} />
      ) : rows.length === 0 ? (
        <StateView
          kind="empty"
          title="No team yet"
          detail="A team is a standing unit with a director and a roster"
          action={
            <Button intent="create" onClick={openCreate}>
              New team
            </Button>
          }
        />
      ) : (
        // One column with one gap, so the strip, the table and the matrix never butt against
        // each other and no block carries its own margin to make room.
        <div className="teams-console">
          <InFlight teams={rows} runs={allRuns} />
          <DepartmentTable
            teams={rows}
            runs={allRuns}
            triggers={allTriggers}
            actions={openActions}
            runsKnown={runsKnown}
            actionsKnown={actionsKnown}
          />
          {/* The staffing matrix repeats the table's Staff column in more detail; always shown. */}
          <section className="teams-matrix-details">
            <h2 className="teams-matrix-heading">Who works where</h2>
            <RosterMatrix teams={rows} />
          </section>
        </div>
      )}
    </>
  );
}

/* -------------------------------------------------------------- readings -- */

/** One derived sentence about every department at once. */
function headlineFor(
  rows: TeamView[],
  runs: TeamRun[],
  actions: TeamAction[],
  answered: boolean,
  readsAnswered: boolean,
): string | undefined {
  if (!answered) return undefined;
  if (rows.length === 0) return "No team yet";

  const parts = [plural(rows.length, "team")];
  const people = specialistsOf(rows).length;
  parts.push(plural(people, "specialist"));

  // Without the task and decision reads there is nothing true to say about work or waiting.
  if (!readsAnswered) return parts.join(" · ");

  const live = runs.filter((run) => teamRunIsAlive(run.state)).length;
  parts.push(live === 0 ? "none at work" : `${live} at work`);

  // "waiting", never a count presented as the daemon's own — see the module header.
  const known = new Set(runs.map((run) => run.team_id));
  const waiting = actions.filter((action) => known.has(runTeam(action, runs) ?? "")).length;
  if (waiting > 0) parts.push(`${plural(waiting, "team action")} waiting`);

  return parts.join(" · ");
}

/**
 * Which department an action belongs to.
 *
 * `GET /team-actions` carries `team_run_id` and nothing else, so the department
 * has to come back through the run list — which is the newest hundred across
 * every department. An action whose run has fallen off the end of that window
 * cannot be attributed, and is counted nowhere rather than counted wrongly.
 */
function runTeam(action: TeamAction, runs: TeamRun[]): string | null {
  return runs.find((run) => run.id === action.team_run_id)?.team_id ?? null;
}

function waitingFor(teamId: string, actions: TeamAction[], runs: TeamRun[]): number {
  return actions.filter((action) => runTeam(action, runs) === teamId).length;
}

function ListError({ error, onRetry }: { error: unknown; onRetry: () => void }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} />;
  return (
    <ErrorNote onRetry={onRetry}>
      The {DAEMON_NAME} is not responding, so nothing is known about the teams.
    </ErrorNote>
  );
}

/* ------------------------------------------------------------ in flight -- */

/**
 * Everything running right now, across every department.
 *
 * Above the table and not inside it, for two reasons. The shallow one is
 * alignment: a live task is the one block a department either has or has not,
 * and while it lived in a card it made every card a different height. The real
 * one is that this is a different question — "what is my organisation doing"
 * does not decompose per department, and you want the running tasks together
 * rather than found by reading six rows.
 *
 * Nothing renders when nothing runs. The headline already says "none at work",
 * so an empty strip would be a second way of saying it and a permanent hole in
 * the page.
 */
function InFlight({ teams, runs }: { teams: TeamView[]; runs: TeamRun[] }) {
  const live = runs.filter((run) => teamRunIsAlive(run.state));
  if (live.length === 0) return null;

  return (
    <section className="teams-flight" aria-label="In flight">
      {/* No count here: the headline above already says how many are at work. */}
      <h2 className="teams-flight-title">In flight</h2>
      <ul className="ui-rows teams-flight-list">
        {live.map((run) => (
          <li key={run.id} className="ui-rows-row">
            <LiveTask run={run} team={teams.find((row) => row.id === run.team_id) ?? null} />
          </li>
        ))}
      </ul>
    </section>
  );
}

/**
 * A task that is running, and what it has cost so far.
 *
 * Its own component so it owns its own `useTeamRun(id)` — the row-scoped hook
 * pattern. This is the one N+1 on the page and it is bounded by
 * `max_live_runs`, which the daemon caps at 4, and only for tasks that are
 * still alive. `cost_usd` exists nowhere else: the run LIST does not carry it,
 * which is why the old page had no cost column and was right not to invent one.
 *
 * `team` can be null. The run list is the newest hundred across every
 * department, so it can carry a run whose department is not in `GET /teams` —
 * deleted while it ran, most plainly. Drawn as a task with no department rather
 * than dropped: a running task nobody can attribute is worth seeing more, not
 * less.
 */
function LiveTask({ run, team }: { run: TeamRun; team: TeamView | null }) {
  const detail = useTeamRun(run.id);

  const spent = detail.data?.cost_usd;
  const ceiling = team?.budget_usd ?? null;
  return (
    <article className="teams-flt">
      {team === null ? (
        <span className="teams-flt-dept teams-flt-orphan">no team</span>
      ) : (
        <Link className="teams-flt-dept" to={`/teams/${team.id}`}>
          {team.name}
        </Link>
      )}
      <Link className="teams-flt-what" to={`/team-runs/${run.id}`} title={run.request}>
        {run.request}
      </Link>
      <span className="teams-flt-when">
        {run.state === "working" ? "" : `${run.state} · `}round {run.round} · <RelativeTime at={run.created_at} />
      </span>
      {spent === undefined ? (
        <span className="teams-flt-spend teams-flt-reading">…</span>
      ) : (
        // The money meter lives here and only here: this is the one place in the pillar where a
        // spend and its ceiling both exist. Money taken is a fact, not work in flight.
        <div className="teams-flt-spend">
          <span className="teams-flt-figure">
            {usd(spent)}
            {ceiling !== null && <span className="teams-figure-of"> / {usd(ceiling)}</span>}
          </span>
          <Meter
            label="spent on this task"
            value={spent}
            ceiling={ceiling}
            format={usd}
            tone="quantity"
            head={false}
          />
        </div>
      )}
      {/* The department's own word, "at work", as in the table and the headline. */}
      <StateBadge domain="department" state="working" />
    </article>
  );
}

/* ---------------------------------------------------------------- table -- */

/**
 * Every department, one per row.
 *
 * A real `<table>` for the reason `RosterMatrix` is one: a department is a row,
 * the readings are columns, and a screen reader that lands in a cell is told
 * both. Built from `div`s it would be a picture of a table.
 *
 * Its own horizontal scroller, so a narrow window slides the table and never
 * the whole document.
 */
function DepartmentTable({
  teams,
  runs,
  triggers,
  actions,
  runsKnown,
  actionsKnown,
}: {
  teams: TeamView[];
  runs: TeamRun[];
  triggers: TeamTrigger[];
  actions: TeamAction[];
  runsKnown: boolean;
  actionsKnown: boolean;
}) {
  // Sorting is the reader's, in memory only: the daemon's order is what a fresh visit shows.
  const [sort, setSort] = useState<{ key: SortKey; dir: "asc" | "desc" } | null>(null);
  const toggle = (key: SortKey) =>
    setSort((prev) =>
      prev === null || prev.key !== key
        ? { key, dir: key === "name" ? "asc" : "desc" }
        : prev.dir === (key === "name" ? "asc" : "desc")
          ? { key, dir: key === "name" ? "desc" : "asc" }
          : null,
    );
  const reading = (team: TeamView): number | string => {
    switch (sort?.key) {
      case "name":
        return team.name.toLowerCase();
      case "staff":
        return headcountOf(team);
      case "live":
        return runsKnown ? runs.filter((r) => r.team_id === team.id && teamRunIsAlive(r.state)).length : -1;
      default:
        return actionsKnown ? waitingFor(team.id, actions, runs) : -1;
    }
  };
  const ordered =
    sort === null
      ? teams
      : [...teams].sort((a, b) => {
          const x = reading(a);
          const y = reading(b);
          const by = typeof x === "string" && typeof y === "string" ? x.localeCompare(y) : Number(x) - Number(y);
          return sort.dir === "asc" ? by : -by;
        });
  const ariaSort = (key: SortKey) =>
    sort?.key !== key ? undefined : sort.dir === "asc" ? ("ascending" as const) : ("descending" as const);
  return (
    <section className="teams-table-block" aria-label="Teams">
      {/* The key to the marks, out of the header cell and above the table, where it reads as a
          sentence instead of squatting under a column title. */}
      <ul className="teams-key" aria-label="What the marks mean">
        <li className="teams-key-title">On its own:</li>
        <li className="teams-key-item">
          <Mark mode="allow" /> does it
        </li>
        <li className="teams-key-item">
          <Mark mode="propose" /> asks first
        </li>
        <li className="teams-key-item">
          <Mark mode="none" /> asks you
        </li>
        <li className="teams-key-item">
          <Mark mode="rule" /> routines armed
        </li>
      </ul>
      <div className="teams-table-scroller">
      <Table label="Every team, with what it is doing now">
        <thead>
          <tr>
            <Th aria-sort={ariaSort("name")}>
              <SortButton label="Team" active={sort?.key === "name"} dir={sort?.dir} onClick={() => toggle("name")} />
            </Th>
            <Th>State</Th>
            <Th num aria-sort={ariaSort("staff")}>
              <SortButton label="Staff" active={sort?.key === "staff"} dir={sort?.dir} onClick={() => toggle("staff")} />
            </Th>
            <Th num aria-sort={ariaSort("live")}>
              <SortButton label="At work" active={sort?.key === "live"} dir={sort?.dir} onClick={() => toggle("live")} />
            </Th>
            <Th num aria-sort={ariaSort("waiting")}>
              <Tip tip="Up to this many team actions may be waiting for a decision. Some may already be in progress.">
                Waiting
              </Tip>
              <SortButton
                label="Sort by waiting"
                glyphOnly
                active={sort?.key === "waiting"}
                dir={sort?.dir}
                onClick={() => toggle("waiting")}
              />
            </Th>
            <Th>On its own</Th>
            {/* Right-aligned because the bars are flushed right: a left-aligned title over
                bars hugging the other edge reads as two columns. The unit is in the key above. */}
            <Th num title="A bar per day with runs, newest on the right.">Pulse</Th>
          </tr>
        </thead>
        <tbody>
          {ordered.map((team) => (
            <DepartmentRow
              key={team.id}
              team={team}
              runs={runs.filter((run) => run.team_id === team.id)}
              triggers={triggers.filter((rule) => rule.team_id === team.id)}
              waiting={actionsKnown ? waitingFor(team.id, actions, runs) : null}
              runsKnown={runsKnown}
            />
          ))}
        </tbody>
      </Table>
      </div>
    </section>
  );
}

type SortKey = "name" | "staff" | "live" | "waiting";

function SortButton({
  label,
  active,
  dir,
  onClick,
  glyphOnly = false,
}: {
  label: string;
  active: boolean;
  dir: "asc" | "desc" | undefined;
  onClick: () => void;
  glyphOnly?: boolean;
}) {
  const glyph = !active ? "↕" : dir === "asc" ? "↑" : "↓";
  return (
    <button type="button" className="teams-sort" data-active={active || undefined} onClick={onClick} aria-label={glyphOnly ? label : undefined}>
      {glyphOnly ? null : label}
      <span aria-hidden="true" className="teams-sort-glyph">
        {glyph}
      </span>
    </button>
  );
}

function DepartmentRow({
  team,
  runs,
  triggers,
  waiting,
  runsKnown,
}: {
  team: TeamView;
  runs: TeamRun[];
  triggers: TeamTrigger[];
  /** `null` while the decisions read has not answered. */
  waiting: number | null;
  runsKnown: boolean;
}) {
  const live = runs.filter((run) => teamRunIsAlive(run.state));

  return (
    <tr>
      <th scope="row" className="teams-row-name">
        {/* The link's `::after` is stretched over the whole row (`tr` is the positioned
            ancestor), so the row is the target; the link stays the keyboard stop. */}
        <div className="teams-row-line">
          <Link to={`/teams/${team.id}`}>{team.name}</Link>
          {/* One line: the clamp is an ellipsis, and the full text is in the title. */}
          <span
            className={team.mission === "" ? "teams-row-remit teams-row-unwritten" : "teams-row-remit"}
            title={team.mission === "" ? undefined : team.mission}
          >
            {team.mission === "" ? "No description yet" : team.mission}
          </span>
        </div>
      </th>
      <Td>
        <RowState live={runsKnown ? live.length : null} waiting={waiting} />
      </Td>
      <Td num>
        <Headcount team={team} />
      </Td>
      <Td num>
        <Ratio value={runsKnown ? live.length : null} ceiling={team.max_live_runs} />
      </Td>
      {/* Upper bound — see the module header. The column says "Waiting", never a
          count the daemon would recognise. */}
      <Td num>
        <Ratio value={waiting} ceiling={team.max_open_actions} />
      </Td>
      <Td>
        <OnItsOwn grants={team.grants} triggers={triggers} />
      </Td>
      <td className="teams-row-pulse">
        {!runsKnown ? (
          <span className="teams-pulse-none">?</span>
        ) : runs.length === 0 ? (
          // Not the sparkline's dashed rail: that reads as a broken chart, and "no tasks" is a fact.
          <span className="teams-pulse-none">no tasks</span>
        ) : (
          <Sparkline
            values={pulseOf(runs)}
            label={`${team.name}: ${pulseLabel(runs.length)}`}
            labelHidden
            titles={pulseTitles(runs)}
            width={96}
            height={20}
          />
        )}
      </td>
    </tr>
  );
}

/**
 * What this department is doing, in one word.
 *
 * Derived, because a department has no state column of its own — it is a
 * standing unit, not a state machine. Working beats waiting: a department can
 * be both, and the one that is spending money is the one worth the badge.
 */
function RowState({ live, waiting }: { live: number | null; waiting: number | null }) {
  // "idle" would be a claim about a read that has not answered.
  const state =
    live === null || waiting === null ? "unknown" : live > 0 ? "working" : waiting > 0 ? "waiting" : "idle";
  // One equal-width track: every state pill is the same length, the text ellipsises.
  return (
    <span className="teams-row-state" title={readState("department", state)?.label}>
      <StateBadge domain="department" state={state} />
    </span>
  );
}

/**
 * How many people, and a mark when that is nobody.
 *
 * Zero is not a small number here, it is a department that cannot work: the
 * daemon will not start a task without a roster. It is marked rather than left
 * to look like any other figure in the column.
 */
function Headcount({ team }: { team: TeamView }) {
  const count = headcountOf(team);
  if (count > 0) return <span className="teams-figure">{count}</span>;
  return (
    <span
      className="teams-figure teams-figure-none"
    >
      0<span className="sr-only">: nobody yet, so no task can start</span>
    </span>
  );
}

/**
 * A reading against its ceiling, as a figure and not a bar.
 *
 * The cards drew these as meters, two per card, twelve on a screen. In a column
 * the comparison the bar was making is already made — the figures sit under each
 * other, tabular, and the eye does it. What a bar adds at that point is ink.
 *
 * At the ceiling it is marked, because `1 / 1` and `0 / 1` are one glyph apart
 * and mean entirely different things.
 */
function Ratio({ value, ceiling }: { value: number | null; ceiling: number }) {
  if (value === null) {
    return (
      <span className="teams-figure">
        ?<span className="teams-figure-of"> / {ceiling}</span>
        <span className="sr-only">: not known yet</span>
      </span>
    );
  }
  const full = ceiling > 0 && value >= ceiling;
  return (
    <span className={full ? "teams-figure teams-figure-full" : "teams-figure"}>
      {value}
      <span className="teams-figure-of"> / {ceiling}</span>
      {full && <span className="sr-only">: at the ceiling</span>}
    </span>
  );
}

/**
 * What happens without you: the three grantable actions, and whether a routine
 * is armed.
 *
 * One column, because it is one question. The absence of a grant row IS the
 * denial — there is no `deny` mode (`core/src/team.rs:375`) — so a kind with
 * nothing is drawn as "asks you", not as a fourth state and not as an error.
 *
 * Marks and not boxes. Filled acts, half drafts and waits, hollow cannot; the
 * shape carries it, so none of this is colour-only, and every mark has its
 * sentence beside it for anything that does not render.
 */
function OnItsOwn({ grants, triggers }: { grants: TeamGrant[]; triggers: TeamTrigger[] }) {
  const armed = triggers.filter((rule) => rule.enabled !== 0);

  return (
    <ul className="teams-alone">
      {GRANTABLE_ACTIONS.map((kind) => {
        const mode = modeOf(grants, kind);
        const said = MODE_SAID[mode];
        const name = POWER_LABEL[kind];
        return (
          <li
            className={`teams-alone-item teams-alone-${mode}`}
            key={kind}
            title={`${name}: ${MODE_SHORT[mode]}`}
          >
            <Mark mode={mode} />
            <span aria-hidden="true">{name}</span>
            <span className="sr-only">
              {name}: {said}
            </span>
          </li>
        );
      })}
      <Routines armed={armed.length} total={triggers.length} />
    </ul>
  );
}

/**
 * What this department may do with one kind of action.
 *
 * `TeamGrant.mode` is a bare `string` on the wire, so a mode this shell has
 * never heard of is possible and is its own answer — the same treatment
 * `StateBadge` gives an unmapped state. It used to fall through to "asks you",
 * which reads as a decision the daemon made rather than as a shell that is
 * behind its daemon.
 */
type Mode = "allow" | "propose" | "none" | "unmapped";

function modeOf(grants: TeamGrant[], kind: string): Mode {
  const raw = grants.find((grant) => grant.kind === kind)?.mode;
  if (raw === undefined) return "none";
  if (raw === "allow" || raw === "propose") return raw;
  return "unmapped";
}

/**
 * Filled acts, half drafts, hollow cannot, and a question mark is this shell's own gap.
 *
 * Drawn as shapes in CSS and not as `●◐○` glyphs: at table size the half and the hollow disc
 * were a hair apart, and a font is free to draw all three at different weights.
 */
function Mark({ mode }: { mode: Mode | "rule" | "rule-off" }) {
  if (mode === "unmapped") {
    return (
      <span className="teams-mark teams-mark-unmapped" aria-hidden="true">
        ?
      </span>
    );
  }
  return <span className={`teams-mark teams-mark-${mode}`} aria-hidden="true" />;
}

/** The visible word beside a mark; the full sentence stays in the screen-reader text. */
const MODE_SHORT: Record<Mode, string> = {
  allow: "does it",
  propose: "asks first",
  none: "asks you",
  unmapped: "unknown",
};

const MODE_SAID: Record<Mode, string> = {
  allow: "does it",
  propose: "asks first",
  none: "asks you",
  unmapped: "this shell has no reading for that mode",
};

/**
 * Whether a clock can start work here without you.
 *
 * A diamond, so it is not read as a fourth power. It says how many are armed
 * and never when the next one fires: the daemon answers that one rule at a time
 * (`GET /team-triggers/{id}/next`), so the soonest across a department would be
 * a query per rule per department, on a page that already carries one N+1. The
 * bench answers it, per rule, where there is room.
 */
function Routines({ armed, total }: { armed: number; total: number }) {
  if (total === 0) return null;
  if (armed === 0) {
    return (
      <li
        className="teams-alone-item teams-alone-rule"
      >
        <Mark mode="rule-off" />
        <span aria-hidden="true">{total}</span>
        <span className="sr-only">
          {plural(total, "routine")}, none armed
        </span>
      </li>
    );
  }
  return (
    <li
      className="teams-alone-item teams-alone-rule teams-alone-armed"
    >
      <Mark mode="rule" />
      <span aria-hidden="true">{armed}</span>
      <span className="sr-only">
        {armed} armed {pluralWord(armed, "routine")}
      </span>
    </li>
  );
}

/* --------------------------------------------------------------- pulse -- */

/**
 * This department's activity, one bucket per day it has a run in.
 *
 * Days and not a fixed span, because there is no fixed span to be had: the run
 * list is the newest hundred across EVERY department, so a department that runs
 * often is represented by a few hours and one that runs rarely by months. The
 * buckets are the days the window actually contains for this department, which
 * is a shape that is true whatever the window turns out to be — and the label
 * says how many runs it is drawn from rather than naming a period.
 */
export function pulseOf(runs: TeamRun[]): number[] {
  return pulseDays(runs).map(([, count]) => count);
}

/**
 * What each bar of the pulse is, one string per bar.
 *
 * The same buckets, said in words: the chart is drawn without an axis on purpose —
 * there is no fixed span to label — so the only honest way to answer "which day is
 * that mark" is per mark, where the pointer already is.
 *
 * Off the same `pulseDays` the heights come from, and not a second copy of the
 * bucketing. Two loops that must agree on an ORDER are two loops free to stop
 * agreeing, and nothing on the screen would say which bar had been mislabelled.
 */
export function pulseTitles(runs: TeamRun[]): string[] {
  return pulseDays(runs).map(([day, count]) => `${plural(count, "run")} on ${day}`);
}

/** The days this department has a run in, oldest first, with how many. */
function pulseDays(runs: TeamRun[]): [string, number][] {
  const perDay = new Map<string, number>();
  for (const run of runs) {
    const day = run.created_at.slice(0, 10);
    perDay.set(day, (perDay.get(day) ?? 0) + 1);
  }
  return [...perDay.entries()].sort(([a], [b]) => a.localeCompare(b));
}

export function pulseLabel(count: number): string {
  if (count === 0) return "no run in the window";
  return `the ${plural(count, "run")} in the window`;
}
