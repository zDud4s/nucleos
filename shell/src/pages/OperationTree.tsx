// §spec diagramas-vivos: one tree in Operação — its cost and abandon, the question it is parked on,
// its metro, and each branch with its diff and journal.
import { useState } from "react";
import { ApiRefusal } from "../data/client";
import { fenceParkFiles, useAnswerOwnerDecision } from "../data/owner-decisions";
import {
  composeWaiting,
  isQueuedTree,
  useAbandonTree,
  useMoveTreeToFront,
  type JournalEntry,
  type Tree,
  type TreeBranch,
  type TreeWaiting,
} from "../data/trees";
import { Button, Disclosure, ErrorNote } from "../ui";
import { ConfirmButton } from "../ui/ConfirmButton";

const INPUT = "min-w-0 flex-1 rounded-sm border border-border bg-transparent px-2 text-sm";

/** What the owner can do to one tree, in the room's detail pane: move it, abandon it, answer its question, read its branches. */
export function TreePane({ tree, onViewDiff }: { tree: Tree; onViewDiff: (branch: string) => void }) {
  return (
    <div className="flex flex-col gap-3">
      {tree.waiting === null ? null : (
        <TreeDecision key={tree.waiting.decision_id} title={tree.title} waiting={tree.waiting} onViewDiff={onViewDiff} />
      )}
      {isQueuedTree(tree) ? <MoveToFront treeId={tree.id} /> : null}
      {tree.state === "finished" ? null : <Abandon treeId={tree.id} />}
      <ul className="flex flex-col gap-3">
        {tree.branches.map((branch) => (
          <li key={branch.name} data-testid={`branch-${tree.id}-${branch.name}`}>
            <BranchSection branch={branch} onViewDiff={() => onViewDiff(branch.name)} />
          </li>
        ))}
      </ul>
    </div>
  );
}

function MoveToFront({ treeId }: { treeId: string }) {
  const move = useMoveTreeToFront();
  return (
    <div data-own className="flex flex-col gap-2">
      <div>
        <Button disabled={move.isPending} onClick={() => move.mutate(treeId)}>
          Move to front
        </Button>
      </div>
      {move.isError ? <ErrorNote>The tree could not be moved.</ErrorNote> : null}
    </div>
  );
}

/** Confirmed before it fires; live branches need a second, forced confirm. */
function Abandon({ treeId }: { treeId: string }) {
  const abandon = useAbandonTree();
  const [reason, setReason] = useState("");
  const { error } = abandon;
  const live = error instanceof ApiRefusal && error.status === 409 && error.message.includes("force") ? error : null;
  const send = (force: boolean) =>
    abandon.mutate({ id: treeId, reason: reason.trim() || "abandoned by owner", force });

  return (
    <div data-own className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        <input
          aria-label="Reason"
          placeholder="Reason"
          className={INPUT}
          value={reason}
          onChange={(event) => setReason(event.target.value)}
        />
        <ConfirmButton
          variant="danger"
          label="Abandon"
          confirmLabel="Abandon tree"
          disabled={abandon.isPending}
          onConfirm={() => send(false)}
        />
      </div>
      {live === null ? (
        abandon.isError ? <ErrorNote>The tree could not be abandoned.</ErrorNote> : null
      ) : (
        <>
          <ErrorNote>{live.message}</ErrorNote>
          <div>
            <ConfirmButton
              variant="danger"
              label="Abandon anyway"
              confirmLabel="Abandon with live branches"
              disabled={abandon.isPending}
              onConfirm={() => send(true)}
            />
          </div>
        </>
      )}
    </div>
  );
}

/** The question the tree is parked on, drawn as the room's decision card and answered in place. */
export function TreeDecision({
  title,
  waiting,
  onViewDiff,
}: {
  title: string;
  waiting: TreeWaiting;
  onViewDiff: (branch: string) => void;
}) {
  const answer = useAnswerOwnerDecision();
  const [text, setText] = useState("");
  // A choice is armed by one click and sent by the next, as in the prototype.
  const [armed, setArmed] = useState<string | null>(null);
  const files = fenceParkFiles(waiting.why);
  const branch = waiting.branch;
  const choices: { key: string; label: string; then: string; send: () => void }[] = [
    ...(files === null
      ? []
      : [
          {
            key: "widen",
            label: "Widen",
            then: "adds the files to the paths this branch may touch",
            send: () => answer.mutate({ id: waiting.decision_id, answer: "widen", widen_paths: files }),
          },
        ]),
    {
      key: "drop",
      label: "Drop branch",
      then: "the parent merges without it",
      send: () => answer.mutate({ id: waiting.decision_id, answer: "", drop: true }),
    },
  ];

  return (
    <section data-own aria-label="Waiting for you" className="q">
      <div className="qh">
        <span className="pill" style={{ color: "var(--tone-pending-fg)" }}>
          Tree decision
        </span>
        <span className="a" style={{ marginLeft: "auto" }}>
          {waiting.wait_human}
        </span>
      </div>
      <div className="qt">{composeWaiting(title, waiting.wait_human)}</div>
      <div className="kv">
        {branch === null ? null : (
          <>
            <span>branch</span>
            <span>{branch}</span>
          </>
        )}
        {files === null ? null : (
          <>
            <span>wants</span>
            <span>{files.join(", ")}</span>
          </>
        )}
      </div>
      <Disclosure label="Why">
        <pre className="whitespace-pre-wrap text-sm">{waiting.why}</pre>
      </Disclosure>
      <div className="opts">
        {choices.map((c) => (
          <button
            key={c.key}
            type="button"
            className={"opt" + (armed === c.key ? " sel" : "")}
            title={"→ " + c.then}
            disabled={answer.isPending}
            onClick={() => {
              if (armed === c.key) c.send();
              else setArmed(c.key);
            }}
          >
            <b>{c.label}</b>
            {armed === c.key ? <span className="a">→ {c.then} · click again to confirm</span> : null}
          </button>
        ))}
      </div>
      {answer.isError ? <ErrorNote>The answer could not be sent.</ErrorNote> : null}
      <form
        className="flex flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          if (text.trim() !== "") answer.mutate({ id: waiting.decision_id, answer: text.trim() });
        }}
      >
        <input
          aria-label="Your answer"
          placeholder={waiting.what_to_do}
          className={INPUT}
          value={text}
          onChange={(event) => setText(event.target.value)}
        />
        <Button type="submit" disabled={answer.isPending || text.trim() === ""}>
          Answer
        </Button>
        {branch === null ? null : <Button onClick={() => onViewDiff(branch)}>View diff</Button>}
      </form>
    </section>
  );
}

function BranchSection({ branch, onViewDiff }: { branch: TreeBranch; onViewDiff: () => void }) {
  const sentences: [string, string | null][] = [
    ["Purpose", branch.purpose],
    ["What it did", branch.what_it_did],
    ["What changes for you", branch.what_changes_for_you],
  ];
  return (
    <div className="flex flex-col gap-2 border-t border-border pt-3">
      <div className="flex items-center justify-between gap-2">
        <h3 className="font-mono text-sm">{branch.name}</h3>
        <div className="flex items-center gap-2">
          <GateMarks gates={branch.gates} />
          {branch.state === null ? null : <span className="text-xs text-text-faint">{branch.state}</span>}
          <Button onClick={onViewDiff}>View diff</Button>
        </div>
      </div>
      {sentences.every(([, text]) => text === null) ? (
        <p className="text-xs text-text-faint">Not closed yet</p>
      ) : (
        <dl className="flex flex-col gap-1 text-sm">
          {sentences.map(([label, text]) =>
            text === null ? null : (
              <div key={label}>
                <dt className="text-xs text-text-faint">{label}</dt>
                <dd>{text}</dd>
              </div>
            ),
          )}
        </dl>
      )}
      {branch.journal.length === 0 ? null : (
        <Disclosure label={`Journal (${branch.journal.length})`}>
          <Timeline entries={branch.journal} />
        </Disclosure>
      )}
    </div>
  );
}

function GateMarks({ gates }: { gates: TreeBranch["gates"] }) {
  if (gates.length === 0) return null;
  return (
    <ul className="flex gap-1" aria-label="Gates">
      {gates.map((gate, index) => (
        <li key={index} className="text-xs text-text-faint" title={gate.name ?? "gate"}>
          {gate.status ?? "unknown"}
        </li>
      ))}
    </ul>
  );
}

function Timeline({ entries }: { entries: JournalEntry[] }) {
  return (
    <ol className="flex flex-col gap-1" aria-label="Journal">
      {entries.map((entry) => (
        <li key={entry.id} className="flex gap-2 text-sm">
          <time className="shrink-0 text-xs text-text-faint" dateTime={entry.at}>
            {new Date(entry.at).toLocaleString("en-GB")}
          </time>
          <span className="shrink-0 text-xs font-medium">{entry.kind}</span>
          <span>{entry.text}</span>
        </li>
      ))}
    </ol>
  );
}
