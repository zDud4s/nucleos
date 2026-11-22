import { useState, type ReactNode } from "react";
import { Link } from "@tanstack/react-router";
import { Paperclip } from "lucide-react";
import { DAEMON_NAME } from "../copy";
import { apiFetch, isApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import { registerPrefetcher } from "../lib/prefetch";
import {
  awaitingYouCount,
  MAIL_QUEUE_LIMIT,
  untriagedCount,
  useEmailConfig,
  useMailCursor,
  useMailQueue,
  useTriage,
  type EmailConfigView,
  type MailCursor,
  type QueuedEmail,
  type TriageOutcome,
} from "../data/mail";
import {
  Button,
  ErrorNote,
  Field,
  PageHeader,
  Panel,
  RefusalNote,
  RelativeTime,
  Row,
  Rows,
  Skeleton,
  StaleNote,
  StateBadge,
  StateView,
  Term,
  Tip,
  useDelayedLoading,
} from "../ui";
import "./mail.css";
import { plural } from "../lib/plural";

/**
 * Mail — the inbound queue, one triage button, and the configuration that
 * decides what the button is even allowed to do.
 *
 * The two facts that shape this page are both in `data/mail.ts`'s header, and
 * neither is the kind of thing this shell usually has to say twice, so it is
 * said again here where it decides what gets drawn:
 *
 * **A triage refusal is a 200, not an error.** `POST /email/triage` never
 * fails for the reasons a person would ask about — the pillar not armed, a
 * batch already running, nothing waiting, a governance gate closed. Every one
 * of those is `{ queued: 0, run_id: null, reason: "…" }`, and `reason` is
 * rendered as a sentence beside the button, `role="status"`, never inside
 * {@link RefusalNote} or {@link ErrorNote} — those are for the daemon not
 * answering at all, which is a different event from the daemon answering no.
 *
 * **A message with no triage class yet is not a message triage read and
 * dismissed.** `triage_class: null` and `triage_class: "noise"` are two
 * different facts about a row, and `ui/state-map.ts`'s `email_class` domain is
 * what keeps the badge from saying the same thing for both.
 *
 * Layout (B2): the one action sits in the header, the search and the class filter share one
 * toolbar, each message is one line, and the configuration is a label/value list at the foot
 * with its explanations behind info marks.
 */

/**
 * One derived sentence about the queue — and, before it, about whether anything
 * is reading the queue at all.
 *
 * The order is the answer to "is everything fine?", which is the question this
 * page is opened with far more often than "what is in it": a pillar that is not
 * enabled, not armed, or whose local triage is stopped makes the count beside
 * the point. The counts are what is left when none of that is wrong, and they
 * lead with the reader's own share of the queue — `urgent` and `action` —
 * rather than with the daemon's backlog.
 *
 * `stale` is not decoration either. When the queue query has failed and rows
 * from an earlier answer are still on screen, this sentence is the page's
 * largest claim about the present, and it must not make one: it says "last
 * known" and hands the rest to {@link StaleNote}.
 */
function headline(
  rows: QueuedEmail[] | undefined,
  config: EmailConfigView | undefined,
  stale: boolean,
): string | undefined {
  if (config !== undefined && !config.enabled)
    return "Mail is not enabled. Nothing is fetched.";
  if (config !== undefined && !config.armed) {
    return "Triage is off. Mail arrives, but nothing sorts it.";
  }
  const stopped = config === undefined ? null : config.local_triage_disabled;
  if (typeof stopped === "string" && stopped !== "")
    return `Local triage is stopped: ${stopped}`;

  if (rows === undefined) return undefined;
  const said = queueSentence(rows);
  return stale ? `Last known: ${said}` : said;
}

function queueSentence(rows: QueuedEmail[]): string {
  if (rows.length === 0) return "The inbound queue is empty";
  const yours = awaitingYouCount(rows);
  const untriaged = untriagedCount(rows);
  const parts = [`${rows.length} in the queue`];
  if (yours > 0) parts.push(`${yours} for you`);
  if (untriaged > 0) parts.push(`${untriaged} not triaged yet`);
  // "needs you" and not the Waiting page's own phrase: that one names a single arithmetic —
  // its six decision lists — and `one-waiting-phrase.test.ts` is the fence that keeps a second
  // page from borrowing it for a different number. This one counts urgent and action mail.
  if (parts.length === 1) parts.push("nothing needs you");
  return parts.join("; ");
}

export function Mail() {
  const [q, setQ] = useState<string | undefined>(undefined);
  const [filter, setFilter] = useState<MailFilter>("all");
  const queue = useMailQueue(q);
  const triage = useTriage();
  const config = useEmailConfig();
  const mailbox = config.data?.mailbox;
  const cursor = useMailCursor(mailbox ?? "", {
    enabled: mailbox !== undefined,
  });

  const rows = queue.data;
  const answered = rows !== undefined;
  const showSkeleton = useDelayedLoading(!answered && !queue.isError);
  const stale = queue.isError && answered;
  // A refusal keeps its own sentence; every other failure is a `StateView` with Retry.
  const refusal =
    queue.isError && !answered && isApiRefusal(queue.error)
      ? queue.error
      : undefined;
  const needsSetup =
    config.data !== undefined && (!config.data.enabled || !config.data.armed);

  return (
    <>
      <PageHeader
        title="Mail"
        headline={headline(rows, config.data, stale)}
        actions={
          <>
            {needsSetup && (
              <Link to="/system/$view" params={{ view: "settings" }}>
                System, Settings
              </Link>
            )}
            <TriageButton triage={triage} />
          </>
        }
      />

      <div className="mail-body">
        <TriageStatus triage={triage} />
        <div className="mail-toolbar">
          <MailSearchBar q={q} onSearch={setQ} />
          {answered && rows.length > 0 && (
            <MailFilterBar rows={rows} filter={filter} onFilter={setFilter} />
          )}
        </div>

        {stale && <StaleNote dataUpdatedAt={queue.dataUpdatedAt} />}
        {refusal !== undefined && <RefusalNote refusal={refusal} />}
        {queue.isError && !answered && refusal === undefined && (
          <StateView
            kind="error"
            title={`Could not reach the ${DAEMON_NAME}`}
            detail="Nothing is known about the queue"
            action={<Button onClick={() => void queue.refetch()}>Retry</Button>}
          />
        )}
        {showSkeleton && (
          <Skeleton label="Reading the mail queue" variant="row" count={6} />
        )}
        {answered && rows.length === 0 && (
          <EmptyQueue
            filtered={q !== undefined}
            onClear={() => setQ(undefined)}
            onRefresh={() => void queue.refetch()}
          />
        )}
        {answered && rows.length > 0 && (
          <QueueList
            rows={rows}
            filter={filter}
            onShowAll={() => setFilter("all")}
          />
        )}

        <ConfigPanel
          config={config}
          cursor={cursor.data}
          cursorLoading={cursor.data === undefined && !cursor.isError}
        />
      </div>
    </>
  );
}

/* ------------------------------------------------------------- triage form -- */

type TriageMutation = ReturnType<typeof useTriage>;

/** The page's one action, in the header with a Tip, as on the other lists. */
function TriageButton({ triage }: { triage: TriageMutation }) {
  return (
    <Tip tip="Sort every message that has no class yet">
      {({ tipId }) => (
        <Button
          intent="go"
          disabled={triage.isPending}
          aria-describedby={tipId}
          onClick={() => triage.mutate()}
        >
          {triage.isPending ? "Triaging…" : "Run triage now"}
        </Button>
      )}
    </Tip>
  );
}

/**
 * The answer to the button, in a live region that is mounted before there is anything to
 * say: a region inserted already holding its text is not reliably announced, one that is
 * filled afterwards is. The request's own failure is an `alert` and stays outside it.
 */
function TriageStatus({ triage }: { triage: TriageMutation }) {
  return (
    <>
      <div className="mail-triage-status" role="status" aria-live="polite">
        {triage.data !== undefined && (
          <TriageOutcomeNote outcome={triage.data} />
        )}
      </div>
      {triage.isError && <TriageRequestError error={triage.error} />}
    </>
  );
}

/**
 * What the daemon said about the batch that was or was not asked for.
 *
 * `reason` is read as a *value*, never as an error: `queued: 0` with a reason
 * is the ordinary shape of "no batch ran right now", not a fault in the
 * request. It sits in the page's live region (`role="status"`) — nothing here interrupts a
 * screen reader the way {@link ErrorNote}'s `alert` would, because nothing broke.
 */
function TriageOutcomeNote({ outcome }: { outcome: TriageOutcome }) {
  if (outcome.queued > 0) {
    const run = outcome.run_id === null ? "" : `, run ${outcome.run_id}`;
    return (
      <p className="mail-outcome">
        Queued {plural(outcome.queued, "message")} for triage{run}
      </p>
    );
  }
  return (
    <p className="mail-outcome">{outcome.reason ?? "Nothing was queued"}</p>
  );
}

/** The request itself did not land — the daemon was not there to answer at all. */
function TriageRequestError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} />;
  return (
    <ErrorNote>{`Could not reach the ${DAEMON_NAME}. No triage batch was requested; try again.`}</ErrorNote>
  );
}

/* --------------------------------------------------------------- the queue -- */

function MailSearchBar({
  q,
  onSearch,
}: {
  q: string | undefined;
  onSearch: (q: string | undefined) => void;
}) {
  // The text is held here and the input is controlled, so it is never remounted when the term
  // that was searched changes — a `key` on the input did that and dropped the focus.
  const [draft, setDraft] = useState(q ?? "");
  const clear = () => {
    setDraft("");
    onSearch(undefined);
  };
  return (
    <form
      className="mail-search"
      role="search"
      aria-label="Search the mail queue"
      onSubmit={(event) => {
        event.preventDefault();
        const text = draft.trim();
        onSearch(text === "" ? undefined : text);
      }}
    >
      {/* The label is still the control's; it is not drawn because the placeholder and the
          button beside it already say "search" twice. */}
      <Field label="Search sender, subject or summary" labelHidden>
        <input
          name="q"
          value={draft}
          placeholder="sender, subject or summary"
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Escape" && (draft !== "" || q !== undefined))
              clear();
          }}
        />
      </Field>
      <div className="mail-search-actions">
        <Button type="submit">Search</Button>
        {q !== undefined && <Button onClick={clear}>Clear</Button>}
      </div>
    </form>
  );
}

/* ------------------------------------------------------------------ filter -- */

type MailFilter = "all" | "yours" | "untriaged" | "noise";

const FILTERS: readonly {
  id: MailFilter;
  label: string;
  matches: (row: QueuedEmail) => boolean;
}[] = [
  { id: "all", label: "All", matches: () => true },
  {
    id: "yours",
    label: "For you",
    matches: (row) =>
      row.triage_class === "urgent" || row.triage_class === "action",
  },
  {
    id: "untriaged",
    label: "Not triaged",
    matches: (row) => row.triage_class === null,
  },
  {
    id: "noise",
    label: "Noise",
    matches: (row) => row.triage_class === "noise",
  },
];

/**
 * One segmented control over the rows already read, with each segment's count — the way to
 * the three messages the headline says are yours without scanning two hundred lines. It
 * narrows what is on screen and asks the daemon nothing.
 */
function MailFilterBar({
  rows,
  filter,
  onFilter,
}: {
  rows: QueuedEmail[];
  filter: MailFilter;
  onFilter: (filter: MailFilter) => void;
}) {
  return (
    <div
      className="mail-filter"
      role="group"
      aria-label="Filter the mail queue by class"
    >
      {FILTERS.map((entry) => (
        <Button
          key={entry.id}
          aria-pressed={filter === entry.id}
          onClick={() => onFilter(entry.id)}
        >
          {entry.label}{" "}
          <span className="mail-filter-n">
            {rows.filter(entry.matches).length}
          </span>
        </Button>
      ))}
    </div>
  );
}

function EmptyQueue({
  filtered,
  onClear,
  onRefresh,
}: {
  filtered: boolean;
  onClear: () => void;
  onRefresh: () => void;
}) {
  if (filtered) {
    return (
      <StateView
        kind="empty"
        title="Nothing matches that search"
        action={<Button onClick={onClear}>Clear search</Button>}
      />
    );
  }
  return (
    <StateView
      kind="empty"
      title="The inbound queue is empty"
      detail="Mail past the retention window is gone"
      action={<Button onClick={onRefresh}>Refresh</Button>}
    />
  );
}

function QueueList({
  rows,
  filter,
  onShowAll,
}: {
  rows: QueuedEmail[];
  filter: MailFilter;
  onShowAll: () => void;
}) {
  const matches =
    FILTERS.find((entry) => entry.id === filter)?.matches ?? (() => true);
  const shown = rows.filter(matches);

  // Hairline-ruled and not a column of cards: this list is read by scanning down it, one line
  // per message.
  return (
    <>
      {shown.length === 0 ? (
        <StateView
          kind="empty"
          title="Nothing in this view"
          action={<Button onClick={onShowAll}>Show all</Button>}
        />
      ) : (
        <Rows label="Mail queue" className="mail-list">
          {shown.map((row) => (
            <MailRow key={row.id} row={row} />
          ))}
        </Rows>
      )}
      {rows.length >= MAIL_QUEUE_LIMIT && (
        <p
          className="mail-ceiling"
          title="Narrow the search to reach further back"
        >
          Showing the newest {MAIL_QUEUE_LIMIT}
        </p>
      )}
    </>
  );
}

function MailRow({ row }: { row: QueuedEmail }) {
  const sender = row.from_name ?? row.from_addr;
  const subject = row.subject ?? "(no subject)";
  return (
    <Row>
      <div className="mail-row-head" data-class={row.triage_class ?? "none"}>
        {/* NULL and "noise" are two different facts and must read as two different badges, see
            this file's header. The badge is the row's ONE coloured mark: the sender verdict and
            the attachment are a word and a glyph beside the facts they qualify. */}
        <span className="mail-row-class">
          <StateBadge domain="email_class" state={row.triage_class} />
        </span>
        <span className="mail-row-from" title={row.from_addr}>
          <span className="mail-row-name">{sender}</span>
          {row.sender_verdict !== null && (
            <SenderMark verdict={row.sender_verdict} />
          )}
        </span>
        {/* One line: the subject, then the triage summary after it, in the same ellipsis. */}
        <span
          className="mail-row-what"
          title={
            row.triage_summary === null
              ? subject
              : `${subject}: ${row.triage_summary}`
          }
        >
          <Link to={`/mail/${row.id}`} className="mail-row-subject">
            {subject}
          </Link>
          {row.triage_summary !== null && (
            <span className="mail-row-summary">{row.triage_summary}</span>
          )}
        </span>
        <span className="mail-row-meta">
          {/* `has_attachments` is an i64 0/1 over the wire, not a boolean. */}
          {row.has_attachments === 1 && (
            <Paperclip
              className="mail-row-clip"
              size={14}
              strokeWidth={1.75}
              role="img"
              aria-label="Has attachments"
            />
          )}
          <RelativeTime at={row.received_at} />
        </span>
      </div>
    </Row>
  );
}

/**
 * A standing decision about the sender, as the word it means rather than the
 * verb that set it. This was a chip, and `pin` wore Acting Green — the tone that
 * says "executing right now", which a sender preference never is. A condition
 * that is not one of the seven tones gets words (DESIGN.md, the Seven Tones
 * Rule). An unfamiliar value is shown as the daemon sent it, in the mono face.
 */
function SenderMark({ verdict }: { verdict: string }) {
  const said =
    verdict === "pin" ? "pinned" : verdict === "mute" ? "muted" : undefined;
  return (
    <span className="mail-row-verdict">{said ?? <code>{verdict}</code>}</span>
  );
}

/* -------------------------------------------------------------- configuration -- */

function ConfigPanel({
  config,
  cursor,
  cursorLoading,
}: {
  config: ReturnType<typeof useEmailConfig>;
  cursor: MailCursor | undefined;
  cursorLoading: boolean;
}) {
  const data = config.data;
  const showSkeleton = useDelayedLoading(data === undefined && !config.isError);
  return (
    <Panel title="Configuration">
      {data !== undefined ? (
        <dl className="mail-config mail-kv">
          <ConfigFact label="Account">
            <span className="mail-config-data">{configAccount(data)}</span>
          </ConfigFact>
          <ConfigFact label="Mailbox">
            <span className="mail-config-data">{configMailbox(data)}</span>
          </ConfigFact>
          <ConfigFact label="State">{configState(data)}</ConfigFact>
          <ConfigFact label="Local triage">
            {configLocalTriage(data)}
          </ConfigFact>
          {data.mailbox && (
            <ConfigFact
              label="Sync position"
              hint={
                <Tip
                  name="About the sync position"
                  tip="Where the fetcher has read up to in the named mailbox."
                />
              }
            >
              <CursorFact
                mailbox={data.mailbox}
                cursor={cursor}
                loading={cursorLoading}
              />
            </ConfigFact>
          )}
          {/* A message the fetcher could not parse is never a row in the queue, only a feed line. */}
          <ConfigFact
            label="Skipped"
            hint={
              <Tip
                name="About skipped messages"
                tip={
                  <>
                    A message the fetcher could not parse is never a row in the
                    queue. It is written only as a feed line of kind{" "}
                    <code className="mail-kind">email_fetch_skipped</code>. Open{" "}
                    <Link to="/feed">the feed</Link> and filter by that kind to
                    read them.
                  </>
                }
              />
            }
          >
            None unparsed
          </ConfigFact>
        </dl>
      ) : config.isError ? (
        isApiRefusal(config.error) ? (
          <RefusalNote refusal={config.error} />
        ) : (
          <StateView
            kind="error"
            size="inline"
            title={`Could not reach the ${DAEMON_NAME}`}
            detail="Nothing is known about the configuration"
            action={
              <Button onClick={() => void config.refetch()}>Retry</Button>
            }
          />
        )
      ) : (
        showSkeleton && (
          <Skeleton label="Reading the mail configuration" lines={3} />
        )
      )}
    </Panel>
  );
}

/** One label/value pair; the info mark, when there is one, follows the label on the same line. */
function ConfigFact({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="mail-config-fact">
      <dt>
        {label}
        {hint}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

/**
 * `enabled && !armed` is a real, standing state and not a transition: mail
 * keeps arriving and retention keeps pruning, and no triage batch is ever
 * asked for until somebody arms the pillar.
 */
function configState(data: EmailConfigView): ReactNode {
  if (!data.enabled) return "Not enabled";
  if (!data.armed) {
    return (
      <>
        Enabled, not <Term term="armed">armed</Term>
      </>
    );
  }
  return (
    <>
      Enabled and <Term term="armed">armed</Term>
    </>
  );
}

function configAccount(data: EmailConfigView): string {
  if (!data.username && !data.host) return "no account configured";
  return [data.username, data.host].filter(Boolean).join("@");
}

function configMailbox(data: EmailConfigView): string {
  if (!data.mailbox) return "no mailbox named";
  return data.mailbox;
}

function configLocalTriage(data: EmailConfigView): string {
  const disabled = (data as { local_triage_disabled?: unknown })
    .local_triage_disabled;
  if (disabled === null) return "nothing is wrong";
  if (typeof disabled === "string") return `disabled: ${disabled}`;
  return "unknown";
}

/* -------------------------------------------------------------- sync cursor -- */

/**
 * Where the fetcher has read up to in the named mailbox. `null` is the daemon
 * saying no cursor row exists — never synced — and is not the same as still
 * loading, which is `undefined` while the query has not answered.
 */
function CursorFact({
  mailbox,
  cursor,
  loading,
}: {
  mailbox: string;
  cursor: MailCursor | undefined;
  loading: boolean;
}) {
  if (loading) return <span className="mail-loading">Reading…</span>;
  if (cursor === null)
    return (
      <span title={`nothing recorded yet for ${mailbox}`}>Never synced</span>
    );
  if (cursor === undefined)
    return (
      <span title="the sync position could not be read">Could not be read</span>
    );
  return (
    <span className="mail-config-data">
      UID validity {cursor.uidvalidity} · last UID {cursor.last_uid}
    </span>
  );
}

// Warm the unfiltered queue when the sidebar link is hovered (#7).
registerPrefetcher("/mail", (qc) =>
  qc.prefetchQuery({
    queryKey: keys.mail.queue(undefined),
    queryFn: () => apiFetch<QueuedEmail[]>("/email/queue"),
    staleTime: 5_000,
  }),
);
