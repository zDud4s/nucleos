import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { DAEMON_NAME } from "../copy";
import { isApiRefusal } from "../data/client";
import { daemonProse } from "../team/prose";
import {
  parseActionPayload,
  teamActionState,
  teamRunIsAlive,
  useCancelTeamRun,
  useDeleteTeamRun,
  useTeamRun,
  useTeamRunActions,
  type TeamAction,
  type TeamItem,
  type TeamRunView,
} from "../data/teams";
import {
  Button,
  ConfirmButton,
  Crumb,
  ErrorNote,
  PageHeader,
  Panel,
  Quiet,
  RefusalNote,
  RelativeTime,
  Row,
  Rows,
  Section,
  Skeleton,
  StaleNote,
  StatCard,
  StateBadge,
  StateView,
  money,
  useDelayedLoading,
  usePaletteGroup,
} from "../ui";
import { usePageKeys } from "../project/pageKeys";
import "./runs.css";
import "./teams.css";

/**
 * One team run, in full.
 *
 * The run advances by the daemon reading its own database on a ten-second
 * tick, so this page polls at `POLL.queue` while the run is live and stops on
 * the tick that lands a terminal state (`useTeamRun`, `data/teams.ts`).
 *
 * The chain's spend is not a number any route answers, so this page shows
 * this run's own cost and links to the root rather than inventing a total.
 */
export function TeamRunDetail() {
  const params = useParams({ strict: false }) as { runId?: string };
  const id = params.runId ?? "";
  const navigate = useNavigate();

  const run = useTeamRun(id);
  const detail = run.data;
  const showSkeleton = useDelayedLoading(detail === undefined && !run.isError);
  const alive = detail !== undefined && teamRunIsAlive(detail.state);
  const actions = useTeamRunActions(id, alive);
  const cancel = useCancelTeamRun();
  const del = useDeleteTeamRun();

  // #3/#4: the way out of a team run, by key. Cancelling and deleting stay hold-to-confirm buttons.
  const toTeams = () => void navigate({ to: "/teams" });
  const toFleet = () => void navigate({ to: "/fleet" });
  usePaletteGroup({
    id: "team-run-actions",
    heading: "This team run",
    items: [
      { id: "team-run-all", label: "All teams", match: "all teams back list", shortcut: "B", run: toTeams },
      { id: "team-run-fleet", label: "Open fleet", match: "open fleet", shortcut: "F", run: toFleet },
    ],
  });
  usePageKeys({ b: toTeams, f: toFleet });

  if (detail === undefined) {
    return (
      <>
        <RunCrumb />
        <PageHeader title="Team run" />
        {run.isError ? (
          <DetailError error={run.error} onRetry={() => void run.refetch()} />
        ) : showSkeleton ? (
          // The strip's own frame and tracks, then the panel under it: the run lands in place.
          <>
            <div className="teams-strip-frame">
              <Skeleton
                label="Loading the run"
                variant="cards"
                count={4}
                gridClassName="teams-strip"
                height="var(--teams-skeleton-stat, 7rem)"
              />
            </div>
            <Skeleton label="Loading the rounds" variant="block" height="12rem" />
          </>
        ) : null}
      </>
    );
  }

  return (
    <>
      <RunCrumb />
      <PageHeader
        /*
          The request, because the request is what this page is about. "Team run" was the
          title on every one of these and told a reader nothing they had not already
          decided by clicking; the sentence somebody actually typed is the only thing on
          the screen that tells this run from the last one. The words that WERE the title
          are the crumb above, which is where a page's kind belongs.
        */
        title={shortRequest(detail.request)}
        headline={
          <>
            {detail.team_id} · started <RelativeTime at={detail.created_at} />
          </>
        }
        /*
          Cancel, alone. The state badge is NOT here, and that is a decision rather than
          an omission: it is the first instrument in the strip below, and a reading drawn
          twice on one screen is two things that can disagree.

          Deleting used to stand beside it, both `intent="stop"` and both a click away —
          two red buttons in one corner, one of which ends the work and one of which ends
          the record of it. They are now different distances away: this is the live
          control and belongs where a live control belongs, and the other is at the foot
          of the page, past everything a reader would want before destroying it.

          Only while live: a run that has already ended has nothing left to stop. A hold
          rather than a click, because it ends work in progress; while the request is out the
          page says so ("Cancelling…") instead of looking untouched.
        */
        actions={
          alive ? (
            <ConfirmButton
              label="Cancel"
              confirmLabel="Cancel this run now"
              variant="danger"
              intent="stop"
              disabled={cancel.isPending}
              onConfirm={() => cancel.mutate(id)}
            />
          ) : undefined
        }
      />

      {/* The title is cut so it cannot take four lines beside Cancel; the whole sentence is here. */}
      {detail.request.length > REQUEST_TITLE_MAX && <p className="teams-run-request">{detail.request}</p>}

      {cancel.isPending && (
        <p className="teams-note" role="status">
          Cancelling…
        </p>
      )}
      {cancel.isError && <CancelNote error={cancel.error} />}

      {/* A poll that failed mid-run leaves the last good read on screen; say how old it is.
          The "updated" line is the one polite live region for a run that changes under you. */}
      {run.isError && <StaleNote dataUpdatedAt={run.dataUpdatedAt} />}
      {alive && !run.isError && run.dataUpdatedAt > 0 && (
        <p className="teams-note" role="status">
          Live · updated <RelativeTime at={new Date(run.dataUpdatedAt).toISOString()} />
        </p>
      )}

      {/* The outcome is the first thing a reader wants, so it sits right under the title at
          body weight. A stopped or expired run must not carry any word or tone of failure
          anywhere on this page — the badge already refuses to, and this must not put it
          back. `why` renders exactly as the daemon wrote it. */}
      {detail.why !== null && <p className="teams-why">{detail.why}</p>}

      <Instruments run={detail} alive={alive} />

      <div className="teams-run-blocks">
      <OriginPanel run={detail} />

      <RoundsPanel items={detail.items} />

      <ActionsPanel
        actions={actions.data ?? []}
        isError={actions.isError}
        error={actions.isError ? actions.error : undefined}
      />

      {/* Last on the page, under a heading that says what it is for. A destructive
          write is not a page action here — it is the end of the thing the page is
          about, and it is reached by scrolling past the run rather than by aiming at
          the same corner as Cancel. `DeleteNote` stays with the control that produced
          it. */}
      <Section label="Ending this run">
        <ConfirmButton
          label="Delete run"
          confirmLabel="Delete it, and its folder"
          variant="danger"
          intent="stop"
          disabled={del.isPending}
          onConfirm={() => del.mutate(id, { onSuccess: () => void navigate({ to: "/teams" }) })}
        />
        {del.isError && <DeleteNote error={del.error} />}
      </Section>
      </div>
    </>
  );
}

/**
 * Where this page sits, and the way back out of it.
 *
 * Above the title rather than under the last panel, which is where "Back to the teams"
 * used to be: a way out reached only by reading the whole run is a way out for whoever
 * no longer needs one. It carries the page's KIND — "Team run", the words this page used
 * to spend its heading on — so that giving the heading to the request costs nothing a
 * reader had.
 */
function RunCrumb() {
  return (
    <Crumb to="/teams" here="Team run">
      Teams
    </Crumb>
  );
}

/**
 * The four readings of a run, on one line under the header.
 *
 * They were three stacked panels — "This run", the origin line and "Cost" — each with a
 * heading, a border and one fact in it, so the first screen of a run was mostly frames.
 * A strip says the same four things in the space one of those panels took, and puts them
 * where an instrument belongs: beside each other, in a row that is read in one movement.
 */
function Instruments({ run, alive }: { run: TeamRunView; alive: boolean }) {
  return (
    // The frame is the strip's query container: a grid cannot query its own width.
    <div className="teams-strip-frame">
      <div className="teams-strip">
        <StatCard label="State" value={<StateBadge domain="team_run" state={run.state} />} />
        <StatCard
          label="Round"
          value={run.round}
          detail={itemCount(run.items.length)}
        />
        {/* `money` and never a raw `toFixed`: every figure in this app that is a spend is
            written by the one formatter, so `$1.25` and `$0.004` are the same reading at
            two magnitudes rather than two conventions. */}
        <StatCard
          label="Cost"
          value={money(run.cost_usd)}
          detail={run.root_id === run.id ? "this run only" : "this run only, in a chain"}
        />
        {/* A word and not a figure, so it is set at the rank a word can be read at: the
            display face at `--text-3xl` turned "between rounds" into two lines of headline
            that outshouted the three readings beside it. The card's job is the same; only
            the type is honest about what is in it. */}
        <StatCard
          label="Director"
          value={
            <span className="text-lg leading-snug" title={run.director_node}>
              {directorNodeText(run.director_node)}
            </span>
          }
        />
      </div>
    </div>
  );
}

function itemCount(n: number): string {
  return n === 1 ? "1 item" : `${n} items`;
}

/** What the daemon's director node means to a reader; the raw id stays in the tooltip. */
const DIRECTOR_NODES: Readonly<Record<string, string>> = {
  none: "between rounds",
  planning: "planning the work",
  replanning: "changing the plan",
  delivering: "handing in the result",
};

function directorNodeText(node: string): string {
  return DIRECTOR_NODES[node] ?? "working";
}

function DetailError({ error, onRetry }: { error: unknown; onRetry: () => void }) {
  if (isApiRefusal(error)) {
    return <RefusalNote refusal={error} sentences={{ not_found: "There is no run with that id.", ...daemonProse(error) }} />;
  }
  return (
    <StateView
      kind="error"
      title={`The ${DAEMON_NAME} is not responding`}
      detail="Nothing is known about this run"
      action={<Button onClick={onRetry}>Retry</Button>}
    />
  );
}

/**
 * A cancel that answers 404 means the run had already ended — the daemon's
 * body says "team not found" about a run, and that wrong noun must never
 * reach the screen.
 */
function CancelNote({ error }: { error: unknown }) {
  if (isApiRefusal(error) && error.status === 404) {
    return (
      <p className="teams-note" role="status">
        This run had already ended.
      </p>
    );
  }
  if (isApiRefusal(error)) return <RefusalNote refusal={error} sentences={daemonProse(error)} />;
  return <ErrorNote>The {DAEMON_NAME} is not responding, so this run was not cancelled.</ErrorNote>;
}

function DeleteNote({ error }: { error: unknown }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} sentences={daemonProse(error)} />;
  return <ErrorNote>The {DAEMON_NAME} is not responding, so this run was not deleted.</ErrorNote>;
}

/* ------------------------------------------------------------------ origin -- */

function OriginPanel({ run }: { run: TeamRunView }) {
  return (
    <Panel title="Details">
      <dl className="runs-kv">
        <div className="runs-fact">
          <dt>Team</dt>
          <dd>
            <Link to={`/teams/${run.team_id}`}>{run.team_id}</Link>
          </dd>
        </div>
        <div className="runs-fact">
          <dt>Origin</dt>
          <dd className="teams-kv-plain">
            <OriginText run={run} />
          </dd>
        </div>
        {run.root_id !== run.id && (
          <div className="runs-fact">
            <dt>Chain</dt>
            <dd className="teams-kv-plain">
              Part of a chain: <Link to={`/team-runs/${run.root_id}`}>see the root</Link>
            </dd>
          </div>
        )}
      </dl>
    </Panel>
  );
}

function OriginText({ run }: { run: TeamRunView }) {
  if (run.parent_id === null && run.trigger_id === null) return <>Asked by you</>;
  if (run.trigger_id !== null) {
    return (
      <>
        A <Link to={`/teams/${run.team_id}`} search={{ tab: "routines" } as never}>routine</Link>
      </>
    );
  }
  return (
    <>
      Another run: <Link to={`/team-runs/${run.parent_id}`}>the run it came from</Link>
    </>
  );
}

/* ------------------------------------------------------------------ rounds -- */

function RoundsPanel({ items }: { items: TeamItem[] }) {
  const rounds = groupByRound(items);
  return (
    <Panel title="Rounds">
      {rounds.length === 0 && <StateView kind="empty" size="inline" title="No items yet" />}
      {rounds.map(([round, rows]) => (
        <div className="teams-round" key={round}>
          <p className="teams-round-head">Round {round}</p>
          <Rows label={`Round ${round}`}>
            {rows.map((item) => (
              <ItemRow key={item.ordinal} item={item} />
            ))}
          </Rows>
        </div>
      ))}
    </Panel>
  );
}

const REQUEST_TITLE_MAX = 120;

function shortRequest(request: string): string {
  return request.length > REQUEST_TITLE_MAX ? `${request.slice(0, REQUEST_TITLE_MAX - 1).trimEnd()}…` : request;
}

function groupByRound(items: TeamItem[]): [number, TeamItem[]][] {
  const byRound = new Map<number, TeamItem[]>();
  for (const item of items) {
    const bucket = byRound.get(item.round) ?? [];
    bucket.push(item);
    byRound.set(item.round, bucket);
  }
  for (const bucket of byRound.values()) bucket.sort((a, b) => a.ordinal - b.ordinal);
  return Array.from(byRound.entries()).sort((a, b) => a[0] - b[0]);
}

function ItemRow({ item }: { item: TeamItem }) {
  return (
    <Row className="teams-item-row">
      {item.run_id !== null ? (
        <Link className="teams-item-agent" to={`/runs/${item.run_id}`}>
          {item.agent_id}
        </Link>
      ) : (
        <span className="teams-item-agent">{item.agent_id}</span>
      )}
      <StateBadge domain="team_item" state={item.state} />
      <p className="teams-item-what">{item.description}</p>
      {/* The delivery is the folder and it shows up in Files — nothing here
          fetches it, so the path is shown as text. */}
      {item.output_path !== null && <p className="teams-item-output">{item.output_path}</p>}
    </Row>
  );
}

/* ----------------------------------------------------------------- actions -- */

function ActionsPanel({
  actions,
  isError,
  error,
}: {
  actions: TeamAction[];
  isError: boolean;
  error: unknown;
}) {
  if (!isError && actions.length === 0) return null;
  return (
    <Panel title="Actions">
      {isError && actions.length === 0 && <ActionsError error={error} />}
      {!isError && actions.length === 0 && <Quiet says="Nothing asked for yet." />}
      {actions.length > 0 && (
        <Rows label="Actions">
          {actions.map((action) => (
            <ActionCard key={action.id} action={action} />
          ))}
        </Rows>
      )}
    </Panel>
  );
}

function ActionsError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} />;
  return <ErrorNote>The {DAEMON_NAME} is not responding, so nothing is known about what this run asked for.</ErrorNote>;
}

/**
 * One thing a department asked the core to do.
 *
 * A refused action is stored `state = 'failed', error = 'rejected'` —
 * `teamActionState` turns that pair into the `rejected` reading so the owner's
 * own "no" never renders as if something broke.
 */
function ActionCard({ action }: { action: TeamAction }) {
  const state = teamActionState(action);
  const payload = parseActionPayload(action.payload);
  return (
    <Row className="teams-action-row">
      <div className="teams-action-head">
        <span className="teams-action-kind">{action.kind}</span>
        <StateBadge domain="team_action" state={state} />
      </div>
      <p className="teams-action-why">{action.why}</p>
      {payload !== null ? (
        <dl className="teams-action-payload" aria-label="Payload">
          {Object.entries(payload).map(([key, value]) => (
            <div className="teams-action-field" key={key}>
              <dt>{key}</dt>
              <dd>{formatPayloadValue(value)}</dd>
            </div>
          ))}
        </dl>
      ) : (
        // A payload this second parse cannot read still shows the raw text —
        // a worse view, not a broken one.
        <pre className="teams-action-raw">{action.payload}</pre>
      )}
      <p className="teams-note">
        {action.ordinal === null ? "The director asked" : "A specialist asked"}
        {": "}
        {action.proposal_id === null ? "this team may do that without asking" : "waiting on a decision"}
      </p>
    </Row>
  );
}

function formatPayloadValue(value: unknown): string {
  if (value === null || value === undefined) return "—";
  if (typeof value === "string") return value === "" ? "—" : value;
  return JSON.stringify(value);
}

/* The Cost panel is now the third instrument in the strip above. The sentence it carried
   — that this is the run's OWN spend and the chain's total is not something the daemon
   answers — is the card's detail line, so the one thing that panel said that a figure
   cannot say is still said. */
