import { useState, type ReactNode } from "react";
import {
  decisionFamily,
  decisionKind,
  fenceParkFiles,
  groupDecisions,
  isAnswerable,
  useAcceptProposals,
  useAnswerOwnerDecision,
  useReopenOwnerDecision,
  type DecisionFamily,
  type DecisionGroup,
  type DecisionKind,
  type OwnerDecision,
} from "../../data/owner-decisions";
import { Button, Disclosure, ErrorNote, Modal, RelativeTime, Row, Rows, Segmented } from "../../ui";
import type { Reading } from "./reading";
import { QUEUES, Queue } from "./shared";

/* ------------------------------------------------------------ decisions -- */

/** How many groups, rows of one group, or handled rows are drawn before "Show more". */
export const PAGE_SIZE = 20;

type KindFilter = "all" | DecisionKind;
type FamilyFilter = "all" | DecisionFamily;

const KIND_OPTIONS: { value: KindFilter; label: string }[] = [
  { value: "all", label: "All" },
  { value: "spec", label: "Spec" },
  { value: "tree", label: "Tree" },
  { value: "ticket", label: "Ticket" },
];

const FAMILY_OPTIONS: { value: FamilyFilter; label: string }[] = [
  { value: "all", label: "All" },
  { value: "blocked", label: "Blocked" },
  { value: "gate", label: "Gate" },
  { value: "land", label: "Land" },
  { value: "other", label: "Other" },
];

/** The citation of an auto-handled row as one line: `path §section "quote"`. */
export function citationLine(d: OwnerDecision): string {
  if (d.citation === null) return "";
  const { spec_path, section, quote } = d.citation;
  return [spec_path, section === "" ? "" : `§${section}`, `"${quote}"`].filter((p) => p !== "").join(" ");
}

/** Why a row was handled without the owner: the closing reason, else the rule or triage that did it. */
function reasonOf(d: OwnerDecision): string {
  return d.closed_reason ?? d.closed_by ?? "";
}

/** The first `PAGE_SIZE` items, and a way to draw the next ones. */
function usePaged<T>(items: T[]): { shown: T[]; more: ReactNode } {
  const [limit, setLimit] = useState(PAGE_SIZE);
  return {
    shown: items.slice(0, limit),
    more:
      items.length > limit ? (
        <div>
          <Button onClick={() => setLimit(limit + PAGE_SIZE)}>Show more</Button>
        </div>
      ) : null,
  };
}

/** One line: question, age, and the small actions. The answer box exists only once asked for. */
function DecisionRow({ decision }: { decision: OwnerDecision }) {
  const [expanded, setExpanded] = useState(false);
  const [answering, setAnswering] = useState(false);
  const [text, setText] = useState("");
  const answer = useAnswerOwnerDecision();
  const answerable = isAnswerable(decision);
  const widenFiles = answerable ? fenceParkFiles(decision.question) : null;
  const where = [decision.tree_id, decision.node_id].filter((x) => x !== null).join(" / ");
  const proposal = decision.proposed_answer;

  return (
    <div
      className={answerable ? "waiting-decision" : "waiting-decision waiting-decision-notice"}
      data-testid={`owner-decision-${decision.id}`}
    >
      <div className="waiting-decision-line">
        {/* Cut with an ellipsis; a click shows the whole text. */}
        <button
          type="button"
          className="waiting-decision-question"
          title={decision.question}
          aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}
          data-waiting-heading
        >
          {decision.question.split("\n")[0]}
        </button>
        <span
          className="waiting-decision-age"
          title={[decision.id, where].filter((x) => x !== "").join(" · ")}
        >
          {answerable ? null : "Notice · "}
          <RelativeTime at={decision.at} />
        </span>
        {answerable ? (
          <span className="waiting-decision-actions">
            {proposal === null || proposal === "" ? null : (
              <span title={`${proposal}\n${citationLine(decision) || "Proposed by triage"}`}>
                <Button
                  variant="primary"
                  disabled={answer.isPending}
                  onClick={() => answer.mutate({ id: decision.id, answer: proposal })}
                >
                  Accept
                </Button>
              </span>
            )}
            {widenFiles === null ? null : (
              <Button
                disabled={answer.isPending}
                onClick={() => answer.mutate({ id: decision.id, answer: "widen", widen_paths: widenFiles })}
              >
                Widen paths
              </Button>
            )}
            <Button aria-expanded={answering} onClick={() => setAnswering(!answering)}>
              Answer
            </Button>
          </span>
        ) : null}
      </div>
      {expanded || answering ? <pre className="waiting-decision-full">{decision.question}</pre> : null}
      {answerable && answering ? (
        <div className="waiting-decision-answer">
          <textarea
            aria-label="Your answer"
            rows={2}
            autoFocus
            value={text}
            onChange={(event) => setText(event.target.value)}
          />
          <Button
            variant="primary"
            disabled={text.trim() === "" || answer.isPending}
            onClick={() => answer.mutate({ id: decision.id, answer: text.trim() })}
          >
            Send
          </Button>
        </div>
      ) : null}
      {answer.isError ? <ErrorNote>The answer could not be sent.</ErrorNote> : null}
    </div>
  );
}

/** One handled row: what closed it and why, the citation on hover, and the way back. */
function HandledRow({ decision }: { decision: OwnerDecision }) {
  const reopen = useReopenOwnerDecision();
  const citation = citationLine(decision);
  const reason = reasonOf(decision);
  const line = reason === "" ? (decision.question.split("\n")[0] ?? "") : reason;
  return (
    <div className="waiting-decision" data-testid={`handled-decision-${decision.id}`}>
      <div className="waiting-decision-line">
        <p className="waiting-decision-text" title={citation === "" ? line : `${line}\n${citation}`}>
          {line}
        </p>
        <span className="waiting-decision-age" title={`${decision.id} · ${decision.closed_by ?? ""}`}>
          {decision.closed_at === null ? decision.closed_by : <RelativeTime at={decision.closed_at} />}
        </span>
        <span className="waiting-decision-actions">
          <Button disabled={reopen.isPending} onClick={() => reopen.mutate(decision.id)}>
            Reopen
          </Button>
        </span>
      </div>
      {reopen.isError ? <ErrorNote>It could not be reopened.</ErrorNote> : null}
    </div>
  );
}

/** Closed by a rule or answered by triage; hidden, and not drawn, until asked for. */
function AutoHandled({ rows }: { rows: OwnerDecision[] }) {
  const [open, setOpen] = useState(false);
  const { shown, more } = usePaged(rows);
  if (rows.length === 0) return null;
  return (
    <Disclosure label={`Auto-handled (${rows.length})`} open={open} onOpenChange={setOpen}>
      {open ? (
        <div className="waiting-decisions-handled">
          <Rows label="Auto-handled decisions">
            {shown.map((d) => (
              <Row dense key={d.id}>
                <HandledRow decision={d} />
              </Row>
            ))}
          </Rows>
          {more}
        </div>
      ) : null}
    </Disclosure>
  );
}

/** The rows of a group that a bulk accept would answer: answerable, with a proposal. */
function acceptable(rows: OwnerDecision[]): OwnerDecision[] {
  return rows.filter((d) => isAnswerable(d) && d.proposed_answer !== null && d.proposed_answer !== "");
}

function proposalsLabel(n: number): string {
  return `Accept ${n} ${n === 1 ? "proposal" : "proposals"}`;
}

/** What the last bulk accept did; it outlives the group it was made on. */
function AcceptOutcome({ accept }: { accept: ReturnType<typeof useAcceptProposals> }) {
  if (accept.isError) return <ErrorNote>The proposals could not be accepted.</ErrorNote>;
  const result = accept.data;
  if (result === undefined) return null;
  return (
    <div role="status" className="text-sm">
      <p>{`Accepted ${result.accepted} · Skipped ${result.skipped} · Failed ${result.failed.length}`}</p>
      {result.failed.length === 0 ? null : (
        <ul className="waiting-decisions-failed">
          {result.failed.map((f) => (
            <li key={f.id}>{`${f.id}: ${f.reason}`}</li>
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * One group: a header line that opens it, with the bulk accept beside it. Closed until asked for,
 * and no row is drawn before then; after that the rows stay mounted, so a half-typed answer
 * survives closing the group.
 */
function Group({
  group,
  accepting,
  onAccept,
}: {
  group: DecisionGroup;
  accepting: boolean;
  onAccept: (rows: OwnerDecision[]) => void;
}) {
  const [open, setOpen] = useState(false);
  const [opened, setOpened] = useState(false);
  const { shown, more } = usePaged(group.rows);
  const proposals = acceptable(group.rows);
  return (
    // The accept button sits beside the disclosure, never inside its toggle.
    <div className="waiting-decisions-group">
      <div className="waiting-decisions-toggle">
        <Disclosure
          label={`${group.name} (${group.rows.length})`}
          open={open}
          onOpenChange={(next) => {
            setOpen(next);
            if (next) setOpened(true);
          }}
        >
          {opened ? (
            <div className="waiting-decisions-body">
              <Rows label={group.name}>
                {shown.map((d) => (
                  <Row dense key={d.id}>
                    <DecisionRow decision={d} />
                  </Row>
                ))}
              </Rows>
              {more}
            </div>
          ) : null}
        </Disclosure>
      </div>
      {proposals.length === 0 ? null : (
        <Button disabled={accepting} onClick={() => onAccept(proposals)}>
          {proposalsLabel(proposals.length)}
        </Button>
      )}
    </div>
  );
}

/**
 * Open decisions, by spec or tree, with kind and family filters. Each row can be answered on its
 * own, and by owner decision a group's proposed answers can also all be accepted in a single
 * action, after a confirmation that lists them. The section has a fixed ceiling: the page never
 * grows with the number of decisions.
 */
export function DecisionsSection({
  view,
  handled,
}: {
  view: Reading<OwnerDecision>;
  handled: OwnerDecision[];
}) {
  const [kind, setKind] = useState<KindFilter>("all");
  const [family, setFamily] = useState<FamilyFilter>("all");
  // A snapshot taken on click: what is sent is exactly what the confirmation lists, even if a
  // refetch changes the group while it is open.
  const [confirming, setConfirming] = useState<OwnerDecision[] | null>(null);
  const accept = useAcceptProposals();
  const rows = (view.rows ?? []).filter((d) => d.status === "open");
  const filtered = rows.filter(
    (d) =>
      (kind === "all" || decisionKind(d) === kind) && (family === "all" || decisionFamily(d) === family),
  );
  const { shown: groups, more: moreGroups } = usePaged(groupDecisions(filtered));

  return (
    <div>
      <Queue
        id={QUEUES.decisions.id}
        title={QUEUES.decisions.title}
        view={view}
        what="the open decisions"
        count={rows.length}
        says={QUEUES.decisions.says}
        notes={<AcceptOutcome accept={accept} />}
      >
        <div className="waiting-decisions-filters">
          <Segmented label="Kind" value={kind} options={KIND_OPTIONS} onChange={setKind} />
          <Segmented label="Family" value={family} options={FAMILY_OPTIONS} onChange={setFamily} />
        </div>
        <div className="waiting-decisions-scroll">
          {groups.map((group) => (
            <Group key={group.key} group={group} accepting={accept.isPending} onAccept={setConfirming} />
          ))}
          {moreGroups}
        </div>
      </Queue>
      <AutoHandled rows={handled} />
      <Modal
        open={confirming !== null}
        onOpenChange={(open) => {
          if (!open) setConfirming(null);
        }}
        title={proposalsLabel(confirming?.length ?? 0)}
        size="md"
        footer={
          <>
            <Button onClick={() => setConfirming(null)}>Cancel</Button>
            <Button
              variant="primary"
              onClick={() => {
                if (confirming !== null) accept.mutate(confirming.map((d) => d.id));
                setConfirming(null);
              }}
            >
              Confirm
            </Button>
          </>
        }
      >
        <ul className="flex flex-col gap-2 text-sm" style={{ maxHeight: "50vh", overflow: "auto" }}>
          {(confirming ?? []).map((d) => (
            <li key={d.id}>
              <p className="truncate text-text-faint" title={d.question}>
                {d.question.split("\n")[0]}
              </p>
              <p style={{ whiteSpace: "pre-wrap" }}>{d.proposed_answer}</p>
            </li>
          ))}
        </ul>
      </Modal>
    </div>
  );
}
