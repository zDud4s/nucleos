import type { ReactNode } from "react";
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
  Skeleton,
  StaleNote,
  StateBadge,
  StateView,
  Tip,
  money,
  readState,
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
          // The two columns' own frame, so the run lands in place.
          <div className="teams-cols">
            <div className="teams-stack">
              <Skeleton label="Loading the run" variant="block" height="8rem" />
              <Skeleton label="Loading the activity" variant="block" height="14rem" />
            </div>
            <div className="teams-stack">
              <Skeleton label="Loading the facts" variant="block" height="12rem" />
            </div>
          </div>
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
            <StateBadge domain="team_run" state={detail.state} /> · {detail.team_id} · started{" "}
            <RelativeTime at={detail.created_at} />
          </>
        }
        /*
          Cancel, alone, and only while live: a run that has already ended has nothing left to
          stop. A hold rather than a click, because it ends work in progress; while the request
          is out the page says so ("Cancelling…") instead of looking untouched. The state is
          drawn once, as the badge in the headline above.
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

      <div className="teams-cols">
        <div className="teams-stack">
          <NowCard items={detail.items} />
          <RoundsPanel items={detail.items} />
        </div>
        <div className="teams-stack">
          <FactsPanel run={detail} />
          <MembersPanel items={detail.items} />
          <ActionsPanel
            actions={actions.data ?? []}
            isError={actions.isError}
            error={actions.isError ? actions.error : undefined}
          />
          {/* Last on the page and quiet: a destructive write is not a page action, it is the end
              of the thing the page is about. `DeleteNote` stays with the control that produced
              it. */}
          <div className="teams-delete">
            <ConfirmButton
              label="Delete run"
              confirmLabel="Delete it, and its folder"
              variant="quiet"
              intent="stop"
              disabled={del.isPending}
              onConfirm={() => del.mutate(id, { onSuccess: () => void navigate({ to: "/teams" }) })}
            />
            {del.isError && <DeleteNote error={del.error} />}
          </div>
        </div>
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

/* ------------------------------------------------------------------ facts -- */

/** One label and its value, the grammar of the run detail's facts; `hint` is the info mark after the label. */
function Fact({ label, hint, children }: { label: string; hint?: ReactNode; children: ReactNode }) {
  return (
    <div className="runs-fact">
      <dt>
        {label}
        {hint}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

function FactsPanel({ run }: { run: TeamRunView }) {
  return (
    <Panel title="Facts">
      <dl className="runs-kv">
        <Fact label="Team">
          <Link to={`/teams/${run.team_id}`}>{run.team_id}</Link>
        </Fact>
        <Fact label="Origin">
          <span className="teams-kv-plain">
            <OriginText run={run} />
          </span>
        </Fact>
        {run.root_id !== run.id && (
          <Fact label="Chain">
            <span className="teams-kv-plain">
              Part of a chain: <Link to={`/team-runs/${run.root_id}`}>see the root</Link>
            </span>
          </Fact>
        )}
        <Fact label="Round">{run.round}</Fact>
        {/* `money` and never a raw `toFixed`: every spend in this app is written by the one formatter. */}
        <Fact
          label="Cost"
          hint={
            <Tip
              name="About this cost"
              tip={
                run.root_id === run.id
                  ? "This run only."
                  : "This run only, not the chain's total: no route answers that."
              }
            />
          }
        >
          {money(run.cost_usd)}
        </Fact>
        <Fact
          label="Director"
          hint={<Tip name="About the director" tip="What the director is doing between rounds." />}
        >
          <span className="teams-kv-plain" title={run.director_node}>
            {directorNodeText(run.director_node)}
          </span>
        </Fact>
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

/** Newest first: the latest round, and inside it the latest item. */
function newestFirst(items: TeamItem[]): TeamItem[] {
  return [...items].sort((a, b) => b.round - a.round || b.ordinal - a.ordinal);
}

/**
 * The item the run is on right now: the newest running one, else the newest of all. A run that
 * is not live shows its last item as "Latest" rather than inventing a current one.
 */
function NowCard({ items }: { items: TeamItem[] }) {
  const ordered = newestFirst(items);
  const running = ordered.find((item) => item.state === "running");
  const item = running ?? ordered[0];
  if (item === undefined) return null;
  const label = running !== undefined ? "Now" : "Latest";
  return (
    <section className="teams-now" aria-label={label}>
      <p className="teams-now-label">{label}</p>
      <div className="teams-now-who">
        {item.run_id !== null ? (
          <Link className="teams-now-name" to={`/runs/${item.run_id}`}>
            {item.agent_id}
          </Link>
        ) : (
          <span className="teams-now-name">{item.agent_id}</span>
        )}
        <StateBadge domain="team_item" state={item.state} />
        <span className="teams-now-round">Round {item.round}</span>
      </div>
      <p className="teams-item-what">{item.description}</p>
      {item.output_path !== null && <p className="teams-item-output">{item.output_path}</p>}
    </section>
  );
}

/** The activity: rounds newest first, each with its items newest first. */
function RoundsPanel({ items }: { items: TeamItem[] }) {
  const rounds = groupByRound(items).reverse();
  return (
    <Panel title="Activity">
      {rounds.length === 0 && <StateView kind="empty" size="inline" title="No items yet" />}
      {rounds.map(([round, rows]) => (
        <div className="teams-round" key={round}>
          <p className="teams-round-head">Round {round}</p>
          <Rows label={`Round ${round}`}>
            {[...rows].reverse().map((item) => (
              <ItemRow key={item.ordinal} item={item} />
            ))}
          </Rows>
        </div>
      ))}
    </Panel>
  );
}

/**
 * Who has worked on this run, from the agents that appear in its rounds, each with the state of
 * its newest item. Nothing here is fetched: the roster is whatever the rounds name.
 */
function MembersPanel({ items }: { items: TeamItem[] }) {
  const latest = new Map<string, string>();
  for (const item of newestFirst(items)) {
    if (!latest.has(item.agent_id)) latest.set(item.agent_id, item.state);
  }
  const members = Array.from(latest.keys()).reverse();
  if (members.length === 0) return null;
  return (
    <Panel title="Members" aside={<span className="teams-count">{members.length}</span>}>
      <ul className="teams-members-list">
        {members.map((agent) => {
          const state = latest.get(agent) ?? "pending";
          const reading = readState("team_item", state);
          return (
            <li className="teams-member" key={agent}>
              <span className="teams-dot" data-tone={reading?.tone ?? "off"} aria-hidden="true" />
              <span className="teams-member-name">{agent}</span>
              <span className="teams-member-state">{reading?.label ?? state}</span>
            </li>
          );
        })}
      </ul>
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
  // Waiting is what needs the owner: a pending action that went through a proposal.
  const waiting = actions.filter((a) => teamActionState(a) === "pending" && a.proposal_id !== null).length;
  return (
    <Panel
      title="Actions"
      aside={waiting > 0 ? <span className="teams-waiting">{waiting} waiting</span> : undefined}
    >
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
