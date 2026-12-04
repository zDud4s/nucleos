import { useState } from "react";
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
  type DecisionKind,
  type OwnerDecision,
} from "../../data/owner-decisions";
import { Button, Disclosure, ErrorNote, Modal, RelativeTime, Row, Rows, Segmented, Tip } from "../../ui";
import type { Reading } from "./reading";
import { QUEUES, Queue } from "./shared";

/* ------------------------------------------------------------ decisions -- */

/** More than this many lines goes behind a `Disclosure`; the log of a failed gate is the usual case. */
const SHORT_LINES = 3;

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

/** The question: three lines or fewer shown, anything longer behind a `Disclosure`. */
function QuestionText({ text }: { text: string }) {
  const long = text.split("\n").length > SHORT_LINES;
  const body = (
    <pre className="text-sm" style={{ maxHeight: "16rem", overflow: "auto", whiteSpace: "pre-wrap" }}>
      {text}
    </pre>
  );
  if (!long) return body;
  const first = text.split("\n")[0] ?? "";
  return (
    <>
      <p className="text-sm">{first.length > 160 ? `${first.slice(0, 160)}…` : first}</p>
      <Disclosure label="Full text">{body}</Disclosure>
    </>
  );
}

function DecisionRow({ decision }: { decision: OwnerDecision }) {
  const [text, setText] = useState("");
  const answer = useAnswerOwnerDecision();
  const answerable = isAnswerable(decision);
  const widenFiles = answerable ? fenceParkFiles(decision.question) : null;
  const where = [decision.tree_id, decision.node_id].filter((x) => x !== null).join(" / ");
  const proposal = decision.proposed_answer;

  return (
    <div
      className={answerable ? "flex flex-col gap-2" : "flex flex-col gap-2 opacity-60"}
      data-testid={`owner-decision-${decision.id}`}
    >
      <p className="text-xs text-text-faint" tabIndex={-1} data-waiting-heading>
        {where === "" ? decision.id : where} · <RelativeTime at={decision.at} />
        {answerable ? null : " · Notice"}
      </p>
      <QuestionText text={decision.question} />
      {answerable ? (
        <>
          <textarea
            aria-label="Your answer"
            className="w-full text-sm"
            rows={2}
            value={text}
            onChange={(event) => setText(event.target.value)}
          />
          {answer.isError ? <ErrorNote>The answer could not be sent.</ErrorNote> : null}
          <div className="flex flex-wrap gap-2">
            {proposal === null || proposal === "" ? null : (
              <span title={citationLine(decision) || "Proposed by triage"}>
                <Button
                  variant="primary"
                  disabled={answer.isPending}
                  onClick={() => answer.mutate({ id: decision.id, answer: proposal })}
                >
                  {`Accept: "${proposal}"`}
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
            <Button
              variant={proposal === null || proposal === "" ? "primary" : undefined}
              disabled={text.trim() === "" || answer.isPending}
              onClick={() => answer.mutate({ id: decision.id, answer: text.trim() })}
            >
              Send
            </Button>
          </div>
        </>
      ) : null}
    </div>
  );
}

/** One handled row: what closed it and why, the citation on hover, and the way back. */
function HandledRow({ decision }: { decision: OwnerDecision }) {
  const reopen = useReopenOwnerDecision();
  const citation = citationLine(decision);
  const reason = reasonOf(decision);
  return (
    <div className="flex flex-col gap-1" data-testid={`handled-decision-${decision.id}`}>
      <p className="text-xs text-text-faint">
        {decision.id} · {decision.closed_by ?? ""}
        {decision.closed_at === null ? null : (
          <>
            {" · "}
            <RelativeTime at={decision.closed_at} />
          </>
        )}
      </p>
      <Tip tip={citation === "" ? reason : `${reason} ${citation}`.trim()}>
        <p className="text-sm" title={citation === "" ? reason : citation}>
          {reason === "" ? decision.question.split("\n")[0] : reason}
        </p>
      </Tip>
      {reopen.isError ? <ErrorNote>It could not be reopened.</ErrorNote> : null}
      <div>
        <Button disabled={reopen.isPending} onClick={() => reopen.mutate(decision.id)}>
          Reopen
        </Button>
      </div>
    </div>
  );
}

/** Closed by a rule or answered by triage; hidden until asked for. */
function AutoHandled({ rows }: { rows: OwnerDecision[] }) {
  if (rows.length === 0) return null;
  return (
    <Disclosure label={`Auto-handled (${rows.length})`}>
      <ul className="flex flex-col gap-3">
        {rows.map((d) => (
          <li key={d.id}>
            <HandledRow decision={d} />
          </li>
        ))}
      </ul>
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
        <ul>
          {result.failed.map((f) => (
            <li key={f.id}>{`${f.id}: ${f.reason}`}</li>
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * Open decisions, by spec or tree, with kind and family filters. Each row can be answered on its
 * own, and by owner decision a group's proposed answers can also all be accepted in a single
 * action, after a confirmation that lists them.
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
  const shown = rows.filter(
    (d) =>
      (kind === "all" || decisionKind(d) === kind) && (family === "all" || decisionFamily(d) === family),
  );
  const groups = groupDecisions(shown);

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
        <div className="flex flex-wrap gap-3">
          <Segmented label="Kind" value={kind} options={KIND_OPTIONS} onChange={setKind} />
          <Segmented label="Family" value={family} options={FAMILY_OPTIONS} onChange={setFamily} />
        </div>
        {groups.map((group) => {
          const proposals = acceptable(group.rows);
          return (
            // The accept button sits beside the disclosure, never inside its toggle.
            <div className="flex items-start gap-2" key={group.key}>
              <div className="min-w-0 flex-1">
                <Disclosure label={`${group.name} (${group.rows.length})`} defaultOpen>
                  <Rows label={group.name}>
                    {group.rows.map((d) => (
                      <Row className="waiting-card waiting-item" key={d.id}>
                        <div className="waiting-item-main">
                          <DecisionRow decision={d} />
                        </div>
                      </Row>
                    ))}
                  </Rows>
                </Disclosure>
              </div>
              {proposals.length === 0 ? null : (
                <Button disabled={accept.isPending} onClick={() => setConfirming(proposals)}>
                  {proposalsLabel(proposals.length)}
                </Button>
              )}
            </div>
          );
        })}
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
