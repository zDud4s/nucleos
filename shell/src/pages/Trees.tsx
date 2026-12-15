import { useState } from "react";
import { BriefingPanel } from "../app/BriefingPanel";
import type { OpsStore } from "../diagrams/common/opsStore";
import { useOpsLive } from "../diagrams/common/useOps";
import { TreeDiagram } from "../diagrams/tree/TreeDiagram";
import { fenceParkFiles, useAnswerOwnerDecision } from "../data/owner-decisions";
import {
  composeCost,
  composeWaiting,
  useBranchDiff,
  useTrees,
  type JournalEntry,
  type Tree,
  type TreeBranch,
} from "../data/trees";
import { Button,Disclosure, ErrorNote, Modal, PageHeader, QueryState, Tip } from "../ui";
import { Diff } from "../ui/Diff";

/** The page's one sentence: how many trees are waiting on the owner. */
function headlineFor(trees: Tree[] | undefined): string | undefined {
  if (trees === undefined) return undefined;
  const waiting = trees.filter((tree) => tree.waiting !== null).length;
  return waiting === 0 ? "Nothing is waiting for you" : `${waiting} waiting for you`;
}

export function Trees() {
  const trees = useTrees();
  const { store } = useOpsLive();
  const [briefing, setBriefing] = useState(false);
  const [diff, setDiff] = useState<{ treeId: string; branch: string } | null>(null);

  return (
    <div className="flex flex-col gap-6">
      <PageHeader
        title="Trees"
        headline={headlineFor(trees.data)}
        actions={<Button onClick={() => setBriefing(true)}>Briefing</Button>}
      />
      <QueryState
        query={trees}
        label="trees"
        empty={<p className="text-sm text-text-faint">No trees yet.</p>}
      >
        {(data) => (
          <ul className="flex flex-col gap-4">
            {data.map((tree) => (
              <li key={tree.id} data-testid={`tree-${tree.id}`}>
                <TreeCard
                  tree={tree}
                  store={store}
                  onViewDiff={(branch) => setDiff({ treeId: tree.id, branch })}
                />
              </li>
            ))}
          </ul>
        )}
      </QueryState>
      <BriefingPanel open={briefing} onOpenChange={setBriefing} />
      <BranchDiffModal target={diff} onClose={() => setDiff(null)} />
    </div>
  );
}

function TreeCard({
  tree,
  store,
  onViewDiff,
}: {
  tree: Tree;
  store: OpsStore;
  onViewDiff: (branch: string) => void;
}) {
  const answer = useAnswerOwnerDecision();
  const [diagram, setDiagram] = useState(false);
  const waiting = tree.waiting;
  const files = waiting === null ? null : fenceParkFiles(waiting.why);
  const diffBranch = waiting?.branch ?? null;

  return (
    <article className="flex flex-col gap-3 rounded-sm border border-border p-4">
      <header className="flex flex-wrap items-baseline justify-between gap-2">
        <h2 className="text-base font-medium">{tree.title}</h2>
        <div className="flex items-center gap-3">
          <span className="text-sm font-medium" data-testid={`tree-state-${tree.id}`}>
            {waiting === null ? tree.state : "Waiting for you"}
          </span>
          <Tip tip="Runs and measured spend for this tree.">
            <span className="text-xs text-text-faint">{composeCost(tree.cost)}</span>
          </Tip>
        </div>
      </header>

      {waiting === null ? null : (
        <section aria-label="Waiting for you" className="flex flex-col gap-2">
          <p className="text-sm">{composeWaiting(tree.title, waiting.wait_human)}</p>
          <Disclosure label="Why">
            <pre className="whitespace-pre-wrap text-sm">{waiting.why}</pre>
          </Disclosure>
          <p className="text-sm text-text-muted">{waiting.what_to_do}</p>
          {answer.isError ? <ErrorNote>The answer could not be sent.</ErrorNote> : null}
          <div className="flex gap-2">
            {files === null ? null : (
              <Tip tip="Adds the files it changed to the paths this branch may touch.">
                <Button
                  variant="primary"
                  disabled={answer.isPending}
                  onClick={() =>
                    answer.mutate({
                      id: waiting.decision_id,
                      answer: "widen",
                      widen_paths: files,
                    })
                  }
                >
                  Authorize
                </Button>
              </Tip>
            )}
            {diffBranch === null ? null : (
              <Button onClick={() => onViewDiff(diffBranch)}>View diff</Button>
            )}
          </div>
        </section>
      )}

      {/* Mounted only while open: a closed diagram reads nothing. */}
      <Disclosure label="Diagram" open={diagram} onOpenChange={setDiagram}>
        {diagram ? (
          <TreeDiagram
            treeId={tree.id}
            cost={tree.cost}
            store={store}
            onViewDiff={onViewDiff}
            journalSeq={Math.max(0, ...tree.branches.flatMap((branch) => branch.journal.map((entry) => entry.seq)))}
          />
        ) : null}
      </Disclosure>

      <ul className="flex flex-col gap-3">
        {tree.branches.map((branch) => (
          <li key={branch.name} data-testid={`branch-${tree.id}-${branch.name}`}>
            <BranchSection branch={branch} onViewDiff={() => onViewDiff(branch.name)} />
          </li>
        ))}
      </ul>
    </article>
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
          {branch.state === null ? null : (
            <span className="text-xs text-text-faint">{branch.state}</span>
          )}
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

/** One branch against its feature branch, drawn with the shared diff. */
function BranchDiffModal({
  target,
  onClose,
}: {
  target: { treeId: string; branch: string } | null;
  onClose: () => void;
}) {
  const diff = useBranchDiff(target?.treeId ?? "", target?.branch ?? "", target !== null);
  return (
    <Modal
      open={target !== null}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title={target === null ? "Diff" : `Diff: ${target.branch}`}
      size="lg"
    >
      {diff.isError ? <ErrorNote>The diff could not be read.</ErrorNote> : null}
      {diff.data === undefined ? null : diff.data.trim() === "" ? (
        <p className="text-sm text-text-faint">No changes.</p>
      ) : (
        <Diff text={diff.data} label={`Diff of ${target?.branch ?? "branch"}`} />
      )}
    </Modal>
  );
}
