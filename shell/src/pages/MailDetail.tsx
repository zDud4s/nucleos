import { useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { Link, useParams } from "@tanstack/react-router";
import { DAEMON_NAME } from "../copy";
import {
  apiFetch,
  isApiRefusal,
  withIdempotencyKey,
  type ApiRefusal,
} from "../data/client";
import { useGuardedAction } from "../lib/useGuardedAction";
import {
  useDownloadAttachment,
  useEmail,
  useRequeue,
  useSaveAllAttachments,
  useSaveAttachment,
  useSenderVerdict,
  type EmailAttachment,
  type EmailDetail,
  type ReplyInput,
  type SavedAttachments,
  type SavedFile,
} from "../data/mail";
import { formatBytes } from "../data/files";
import {
  Button,
  ConfirmButton,
  Crumb,
  ErrorNote,
  PageHeader,
  Panel,
  readState,
  RefusalNote,
  RelativeTime,
  Row,
  Rows,
  Skeleton,
  StateBadge,
  StateView,
  Tip,
  useDelayedLoading,
} from "../ui";
import "./mail.css";
import { plural } from "../lib/plural";

/**
 * One message: who sent it, its body, its attachments, a reply, a standing
 * decision about the sender, and what triage made of it.
 *
 * The shape follows `RunDetail.tsx` — a route-parameter guard, a not-found
 * guard, then the real page — for the same reason: `$emailId` is a string
 * anybody can type into a bookmark, and neither guard is a state a person can
 * reach from a link this shell draws itself.
 *
 * Every refusal on this page is read as what it actually is rather than
 * flattened into "something went wrong": a pruned body is not offered a
 * requeue at all, the two indistinguishable 409s on requeue are narrowed by
 * what the page already knows, and a reply's refusal is the daemon's own bare
 * prose, quoted rather than replaced. See `data/mail.ts`'s header for the
 * routes this reads and writes.
 *
 * Layout: a label/value list of the message's own facts, with the standing decision about
 * the sender as one of its rows; the one related action on the message itself (requeue) in the
 * header; the body, attachments and reply; and the classifier's reading last.
 */
export function MailDetail() {
  const params = useParams({ strict: false }) as { emailId?: string };
  const id = Number(params.emailId);
  const valid = Number.isSafeInteger(id) && id > 0;

  if (!valid) return <UnknownEmail raw={params.emailId} />;
  return <KnownEmail id={id} />;
}

function UnknownEmail({ raw }: { raw: string | undefined }) {
  return (
    <>
      <Crumb to="/mail">Mail</Crumb>
      <PageHeader title="Message" />
      <StateView
        kind="error"
        title="Not a message id"
        detail={`${raw ?? "(nothing)"}: messages are numbered`}
        action={<Link to="/mail">Back to Mail</Link>}
      />
    </>
  );
}

function KnownEmail({ id }: { id: number }) {
  const email = useEmail(id);
  const detail = email.data;
  const showSkeleton = useDelayedLoading(
    detail === undefined && !email.isError,
  );

  if (detail === undefined) {
    return (
      <>
        <Crumb to="/mail">Mail</Crumb>
        <PageHeader title="Message" />
        {email.isError ? (
          <DetailError
            error={email.error}
            onRetry={() => void email.refetch()}
          />
        ) : showSkeleton ? (
          <Skeleton label="Loading the message" variant="row" count={4} />
        ) : null}
      </>
    );
  }

  return <LoadedEmail id={id} detail={detail} />;
}

function LoadedEmail({ id, detail }: { id: number; detail: EmailDetail }) {
  const requeue = useRequeue(id);
  // Eligibility is `body_text IS NOT NULL`, never the triage class: a merely misclassified
  // message is exactly as requeueable as one triage never reached. See `data/mail.ts`'s
  // `EmailDetail` header. A pruned body is said once, in the Body panel, and here the action is
  // simply not offered.
  const eligible = detail.body_text !== null;

  return (
    <>
      {/* The way back, once and at the top. */}
      <Crumb to="/mail">Mail</Crumb>
      <PageHeader
        title={detail.subject ?? "(no subject)"}
        actions={
          eligible ? (
            <ConfirmButton
              label="Requeue for triage"
              confirmLabel="Requeue it now"
              variant="quiet"
              disabled={requeue.isPending}
              onConfirm={() => requeue.mutate()}
            />
          ) : undefined
        }
      />
      <div className="mail-body">
        {requeue.isError && <RequeueError error={requeue.error} />}
        {requeue.isSuccess && (
          <p className="mail-outcome" role="status">
            Requeued for triage
          </p>
        )}

        {/* The message is what somebody came to read: who, when, then the text. The classifier's
          reading of it is pipeline detail and stands last. */}
        <DetailsPanel email={detail} />
        <BodyPanel email={detail} />
        {detail.has_attachments === 1 && (
          <AttachmentsPanel emailId={id} attachments={detail.attachments} />
        )}
        <ReplyForm to={detail.from_addr} subject={detail.subject} />
        <TriagePanel email={detail} />
      </div>
    </>
  );
}

/** What triage called it, in the badge's own words from the same map. A class the map does not know is quoted raw. */
function classWords(triageClass: string | null): string {
  if (typeof triageClass !== "string") return "not triaged yet";
  return (
    readState("email_class", triageClass)?.label ?? `triaged as ${triageClass}`
  );
}

function DetailError({
  error,
  onRetry,
}: {
  error: unknown;
  onRetry: () => void;
}) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{ not_found: "there is no message with that number" }}
      />
    );
  }
  return (
    <StateView
      kind="error"
      title={`Could not reach the ${DAEMON_NAME}`}
      detail="Nothing is known about this message"
      action={<Button onClick={onRetry}>Retry</Button>}
    />
  );
}

/* ---------------------------------------------------------------- facts -- */

/** One label/value row of a `mail-kv` list; the info mark, when there is one, follows the label. */
function Fact({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="mail-detail-fact">
      <dt>
        {label}
        {hint}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

/**
 * Who sent it, when, what triage called it, and the standing decision about the sender with the
 * buttons that change it on the same row. One place for the sender's actions.
 */
function DetailsPanel({ email }: { email: EmailDetail }) {
  const verdict = useSenderVerdict();
  const standing = email.sender_verdict;

  return (
    <Panel title="Details">
      <div className="mail-detail-facts">
      <dl className="mail-kv mail-kv-pairs mail-detail-meta">
        <Fact label="From">
          <span className="mail-detail-ellipsis" title={email.from_addr}>
            {email.from_name ?? email.from_addr}
            {email.from_name !== null && (
              <span className="mail-detail-address"> {email.from_addr}</span>
            )}
          </span>
        </Fact>
        <Fact label="Received">
          <RelativeTime at={email.received_at} />
        </Fact>
        <Fact label="Class">
          <StateBadge domain="email_class" state={email.triage_class} />
        </Fact>
        <Fact
          label="Sender"
          hint={
            <Tip
              name="About standing decisions"
              tip="A standing decision is about the sender and covers every message from them. The triage class is about this one message only. Pinned mail keeps being surfaced in full; muted mail stops being surfaced."
            />
          }
        >
          <span className="mail-detail-sender">
            <span className="mail-detail-standing" title={email.from_addr}>
              {standingWord(standing)}
            </span>
            <span
              className="mail-detail-verdict-actions"
              role="group"
              aria-label="Standing decision about this sender"
            >
              {/* `aria-pressed` and a rung of the neutral ladder, never a tone: pinning a sender is a
                  preference, and Acting Green is the colour of something executing right now. */}
              <Button
                aria-pressed={standing === "pin"}
                disabled={verdict.isPending}
                onClick={() =>
                  verdict.mutate({ address: email.from_addr, verdict: "pin" })
                }
              >
                Pin
              </Button>
              {/* The one action here with a consequence you would not see: muted mail stops being
                  surfaced, and nothing on this page would ever say so again. It asks twice. */}
              <span
                className="mail-detail-verdict-mute"
                data-set={standing === "mute" ? "true" : undefined}
              >
                <ConfirmButton
                  label="Mute"
                  confirmLabel="Mute them now"
                  /* The address goes to the ear, not into the label: it would reserve the width of
                     the whole address on a button that reads "Mute". */
                  sayAs={`Mute ${email.from_addr}: their mail stops being surfaced`}
                  variant="ghost"
                  disabled={verdict.isPending || standing === "mute"}
                  onConfirm={() =>
                    verdict.mutate({
                      address: email.from_addr,
                      verdict: "mute",
                    })
                  }
                />
              </span>
              {standing !== null && (
                <Button
                  disabled={verdict.isPending}
                  onClick={() =>
                    verdict.mutate({ address: email.from_addr, verdict: null })
                  }
                >
                  Clear
                </Button>
              )}
            </span>
          </span>
        </Fact>
      </dl>
      </div>
      {verdict.isSuccess && (
        <p className="mail-outcome" role="status">
          {verdictRecorded(verdict.variables?.verdict)}
        </p>
      )}
      {verdict.isError && <VerdictError error={verdict.error} />}
    </Panel>
  );
}

/** What is standing, in a word: the fact the buttons beside it act on. */
function standingWord(verdict: string | null): string {
  if (verdict === "pin") return "Pinned";
  if (verdict === "mute") return "Muted";
  return "No standing decision";
}

/** What the press just recorded, naming which of the three buttons it was. */
function verdictRecorded(verdict: "pin" | "mute" | null | undefined): string {
  if (verdict === "pin") return "recorded: this sender is pinned";
  if (verdict === "mute") return "recorded: this sender is muted";
  if (verdict === null)
    return "recorded: no standing decision about this sender";
  return "recorded";
}

function VerdictError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{ not_found: "no mail has ever arrived from that address" }}
      />
    );
  }
  return (
    <ErrorNote>{`Could not reach the ${DAEMON_NAME}. That decision was not recorded; try again.`}</ErrorNote>
  );
}

/**
 * What triage made of the message. Last, because it is how the pipeline reached its answer and
 * not what the message says. The class itself is in the details above, said once.
 */
function TriagePanel({ email }: { email: EmailDetail }) {
  return (
    <Panel title="Triage">
      <dl className="mail-kv">
        <Fact label="Triaged">
          {email.triaged_at === null ? (
            "not yet"
          ) : (
            <RelativeTime at={email.triaged_at} />
          )}
        </Fact>
        {email.triage_summary !== null && (
          <Fact label="Summary">
            <span className="mail-detail-ellipsis" title={email.triage_summary}>
              {email.triage_summary}
            </span>
          </Fact>
        )}
        {/* Only when the two disagree. Said whenever it was present, it printed the badge's own
            words a second time: one fact under two names. What is worth reading is the
            disagreement, and the rule that settled it. */}
        {email.model_class !== null &&
          email.model_class !== email.triage_class && (
            <Fact label="Model said">
              {classWords(email.model_class)}
              <span className="mail-detail-address"> {email.model_class}</span>
            </Fact>
          )}
        {email.priority_rule !== null && (
          <Fact label="Overridden by">{email.priority_rule}</Fact>
        )}
      </dl>
    </Panel>
  );
}

function RequeueError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{
          // `eligible` above already ruled out the pruned-body 409 — a 409
          // that still arrives here can only be the other, indistinguishable
          // one: a live triage run already holds this message.
          conflict:
            "a triage run is already holding this message: try again once it finishes",
          not_found:
            "this message is no longer in the queue: it may have been swept",
        }}
      />
    );
  }
  return (
    <ErrorNote>{`Could not reach the ${DAEMON_NAME}. Nothing was requeued; try again.`}</ErrorNote>
  );
}

/* ----------------------------------------------------------------- body -- */

function BodyPanel({ email }: { email: EmailDetail }) {
  return (
    <Panel title="Body">
      {typeof email.body_text !== "string" ? (
        <StateView
          kind="empty"
          size="inline"
          title="This message's body was pruned by retention"
          detail="Only its details remain. It cannot be requeued for triage"
        />
      ) : (
        <pre className="mail-detail-body">{email.body_text}</pre>
      )}
    </Panel>
  );
}

/* ---------------------------------------------------------- attachments -- */

function AttachmentsPanel({
  emailId,
  attachments,
}: {
  emailId: number;
  attachments: EmailAttachment[];
}) {
  const saveAll = useSaveAllAttachments(emailId);

  return (
    <Panel
      title="Attachments"
      aside={
        attachments.length > 1 ? (
          <Button disabled={saveAll.isPending} onClick={() => saveAll.mutate()}>
            Save all
          </Button>
        ) : undefined
      }
    >
      <Rows label="Attachments">
        {attachments.map((attachment) => (
          <AttachmentRow
            key={attachment.position}
            emailId={emailId}
            attachment={attachment}
          />
        ))}
      </Rows>
      {saveAll.isSuccess && <SavedAllNote result={saveAll.data} />}
      {saveAll.isError && (
        <AttachmentError
          error={saveAll.error}
          what="not everything could be saved"
        />
      )}
    </Panel>
  );
}

function SavedAllNote({ result }: { result: SavedAttachments }) {
  const where = result.folder === "" ? "the files root" : result.folder;
  return (
    <p className="mail-outcome" role="status">
      Saved {plural(result.filenames.length, "file")} to {where}:{" "}
      {result.filenames.join(", ")}
    </p>
  );
}

function AttachmentRow({
  emailId,
  attachment,
}: {
  emailId: number;
  attachment: EmailAttachment;
}) {
  const save = useSaveAttachment(emailId);
  const download = useDownloadAttachment(emailId);
  const senderName = attachment.filename ?? `attachment ${attachment.position}`;

  // One row of the panel's hairline-ruled list: name, type and size, then both actions in one
  // grammar on the same line, and any outcome spanning the row underneath.
  return (
    <Row className="mail-detail-attachment">
      <span className="mail-detail-attachment-name" title={senderName}>
        {senderName}
      </span>
      <span className="mail-detail-attachment-meta">
        <span
          className="mail-detail-attachment-type"
          title={attachment.mime_type ?? undefined}
        >
          {attachment.mime_type ?? "unknown type"}
        </span>
        <span aria-hidden="true">·</span>
        <span>{formatBytes(attachment.size_bytes)}</span>
      </span>
      <Button
        disabled={download.isPending}
        onClick={() =>
          download.mutate({
            position: attachment.position,
            suggestedName: senderName,
          })
        }
      >
        Download
      </Button>
      <Button
        disabled={save.isPending}
        onClick={() => save.mutate(attachment.position)}
      >
        Save to files
      </Button>
      {/* The name shown here is the one the DAEMON wrote it under — sanitised
          and de-collided, and never assumed to be `senderName` above; the two
          can legitimately differ for the same attachment. */}
      {save.isSuccess && <SavedOneNote result={save.data} />}
      {save.isError && (
        <AttachmentError
          error={save.error}
          what="that attachment could not be saved"
        />
      )}
      {download.isError && (
        <AttachmentError
          error={download.error}
          what="that attachment could not be downloaded"
        />
      )}
    </Row>
  );
}

function SavedOneNote({ result }: { result: SavedFile }) {
  const where = result.folder === "" ? "the files root" : result.folder;
  return (
    <p className="mail-outcome" role="status">
      Saved as <code>{result.filename}</code> in {where}
    </p>
  );
}

function AttachmentError({ error, what }: { error: unknown; what: string }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{
          unavailable:
            "no files folder is configured: nothing can be saved to disk",
        }}
      />
    );
  }
  return (
    <ErrorNote>{`Could not reach the ${DAEMON_NAME}: ${what}.`}</ErrorNote>
  );
}

/* ---------------------------------------------------------------- reply -- */

/**
 * Reply to the sender.
 *
 * The form is always open (see `useSendReply`'s doc comment), and a daemon with
 * nowhere to send from answers 503 only after Send is pressed. That refusal, and every
 * other one this route makes, is bare prose the daemon wrote on purpose, and
 * {@link daemonProse} is what lets it through verbatim instead of being replaced by this
 * shell's own generic copy.
 */
function ReplyForm({ to, subject }: { to: string; subject: string | null }) {
  // One Idempotency-Key per Send intent; a double press while in flight rejoins the same call.
  const [outcome, setOutcome] = useState<
    { ok: true } | { ok: false; error: unknown } | null
  >(null);
  const send = useGuardedAction((intent, input: ReplyInput) =>
    apiFetch<void>(
      "/email/send",
      withIdempotencyKey(
        { method: "POST", body: JSON.stringify(input) },
        intent.key,
      ),
    ),
  );
  const [body, setBody] = useState("");
  const sendRef = useRef<HTMLSpanElement>(null);
  // The daemon may omit a field the type says is always present; absent is not null.
  const replySubject =
    typeof subject !== "string"
      ? "Re:"
      : subject.startsWith("Re:")
        ? subject
        : `Re: ${subject}`;

  // Ctrl/Cmd+Enter arms Send, the same first press a pointer makes; it never sends by itself.
  const armOnChord = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
      event.preventDefault();
      sendRef.current?.querySelector("button")?.click();
    }
  };

  return (
    <Panel title="Reply">
      <form
        className="mail-detail-reply mail-stack"
        onSubmit={(event) => event.preventDefault()}
      >
        {/* To and Subject are fixed by the message being answered, so they are facts and not
            inputs: nothing to tab through, nothing that looks like a place to type. */}
        <dl className="mail-kv mail-detail-meta">
          <Fact label="To">
            <span className="mail-detail-ellipsis" title={to}>
              {to}
            </span>
          </Fact>
          <Fact label="Subject">
            <span className="mail-detail-ellipsis" title={replySubject}>
              {replySubject}
            </span>
          </Fact>
        </dl>
        <label className="mail-detail-reply-field">
          <span>Message</span>
          <textarea
            rows={6}
            value={body}
            onChange={(event) => setBody(event.target.value)}
            onKeyDown={armOnChord}
          />
        </label>
        <span className="mail-detail-send">
          <span ref={sendRef}>
            <ConfirmButton
              label="Send"
              confirmLabel="Send it now"
              sayAs={`Send this reply to ${to}`}
              variant="approve"
              intent="go"
              disabled={body.trim() === "" || send.pending}
              onConfirm={() => {
                setOutcome(null);
                send.run({ to, subject: replySubject, body: body.trim() }).then(
                  () => {
                    setBody("");
                    setOutcome({ ok: true });
                  },
                  (error: unknown) => setOutcome({ ok: false, error }),
                );
              }}
            />
          </span>
          <Tip
            name="About sending"
            tip="If no sending account is set up, Send will say so. Ctrl+Enter arms Send."
          />
        </span>
      </form>
      {outcome?.ok === true && (
        <p className="mail-outcome" role="status">
          Sent to {to}
        </p>
      )}
      {outcome?.ok === false && <SendError error={outcome.error} />}
    </Panel>
  );
}

function SendError({ error }: { error: unknown }) {
  if (isApiRefusal(error))
    return <RefusalNote refusal={error} sentences={daemonProse(error)} />;
  return (
    <ErrorNote>{`Could not reach the ${DAEMON_NAME}. Nothing was sent; try again.`}</ErrorNote>
  );
}

/**
 * Turn a refusal's own detail into a page-specific sentence, keyed by its
 * code — the pattern `RunDetail.tsx` uses for the same reason: `RefusalNote`
 * prefers page copy over its shared floor, so handing back `{ [code]: prose }`
 * is what makes the daemon's exact words win over this shell's generic
 * reading of the same status.
 */
function daemonProse(refusal: ApiRefusal): Record<string, string> {
  const prose = refusal.detail.trim();
  return prose === "" || prose === refusal.code
    ? {}
    : { [refusal.code]: prose };
}
