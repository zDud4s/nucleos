// §spec diagramas-vivos: one tree in Operação — its cost and abandon, the question it is parked on,
// its metro, and each branch with its diff and journal.
import { useState } from "react";
import { ApiRefusal } from "../data/client";
import { fenceParkFiles, useAnswerOwnerDecision } from "../data/owner-decisions";
import {
  composeCost,
  composeWaiting,
  isQueuedTree,
  useAbandonTree,
  useMoveTreeToFront,
  type JournalEntry,
  type Tree,
  type TreeBranch,
  type TreeWaiting,
} from "../data/trees";
import type { OpsStore } from "../diagrams/common/opsStore";
import { useTreeJob } from "../diagrams/tree/data";
import { TreeDiagram } from "../diagrams/tree/TreeDiagram";
import { Button, Disclosure, ErrorNote, Tip } from "../ui";
import { ConfirmButton } from "../ui/ConfirmButton";
import { NO_PROJECT } from "./operationSearch";

const INPUT = "min-w-0 flex-1 rounded-sm border border-border bg-transparent px-2 text-sm";

export function TreeDetail({
  tree,
  store,
  onViewDiff,
}: {
  tree: Tree;
  store: OpsStore;
  onViewDiff: (branch: string) => void;
}) {
  const job = useTreeJob(tree.id);
  return (
    <div className="flex flex-col gap-3">
      <header data-own className="flex flex-wrap items-baseline justify-between gap-2">
        <h2 className="text-base font-medium">{tree.title}</h2>
        <div className="flex items-center gap-3">
          {job.data === undefined ? null : (
            <span className="text-xs text-text-faint">{job.data.project_id ?? NO_PROJECT}</span>
          )}
          <span className="text-sm font-medium" data-testid={`tree-state-${tree.id}`}>
            {tree.waiting === null ? tree.state : "Waiting for you"}
          </span>
          <Tip tip="Runs and measured spend for this tree.">
            <span className="text-xs text-text-faint">{composeCost(tree.cost)}</span>
          </Tip>
        </div>
      </header>

      {isQueuedTree(tree) ? <MoveToFront treeId={tree.id} /> : null}
      {tree.state === "finished" ? null : <Abandon treeId={tree.id} />}
      {tree.waiting === null ? null : (
        <Parked
          key={tree.waiting.decision_id}
          title={tree.title}
          waiting={tree.waiting}
          onViewDiff={onViewDiff}
        />
      )}

      <TreeDiagram
        treeId={tree.id}
        cost={tree.cost}
        store={store}
        onViewDiff={onViewDiff}
        journalSeq={Math.max(0, ...tree.branches.flatMap((branch) => branch.journal.map((entry) => entry.seq)))}
      />

      <ul data-own className="flex flex-col gap-3">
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

/** The question the tree is parked on, answered in place. */
function Parked({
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
  const files = fenceParkFiles(waiting.why);
  const branch = waiting.branch;

  return (
    <section data-own aria-label="Waiting for you" className="flex flex-col gap-2">
      <p className="text-sm">{composeWaiting(title, waiting.wait_human)}</p>
      <Disclosure label="Why">
        <pre className="whitespace-pre-wrap text-sm">{waiting.why}</pre>
      </Disclosure>
      <p className="text-sm text-text-muted">{waiting.what_to_do}</p>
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
          className={INPUT}
          value={text}
          onChange={(event) => setText(event.target.value)}
        />
        <Button type="submit" disabled={answer.isPending || text.trim() === ""}>
          Answer
        </Button>
        {files === null ? null : (
          <Tip tip="Adds the files it changed to the paths this branch may touch.">
            <Button
              variant="primary"
              disabled={answer.isPending}
              onClick={() => answer.mutate({ id: waiting.decision_id, answer: "widen", widen_paths: files })}
            >
              Authorize
            </Button>
          </Tip>
        )}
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
