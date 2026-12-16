import { useState } from "react";
import { Link } from "@tanstack/react-router";
import { fenceParkFiles, useAnswerOwnerDecision } from "../../data/owner-decisions";
import type { StateMachine } from "../../data/project-states";
import { composeCost } from "../../data/trees";
import { Button, ErrorNote, Tip } from "../../ui";
import { BranchMachine } from "./BranchMachine";
import type { NodeRuns, OpenDecision } from "./data";
import { ladderLine, stepWord, type TreeNodeModel } from "./model";
import { NodeStop } from "./NodeStop";

/** The parked question, answered in place: Authorize when it names files, or a free answer. */
function ParkedQuestion({ decision }: { decision: OpenDecision }) {
  const answer = useAnswerOwnerDecision();
  const [text, setText] = useState("");
  const files = fenceParkFiles(decision.question);
  return (
    <div className="flex flex-col gap-2">
      <pre className="max-h-48 overflow-auto whitespace-pre-wrap text-sm">{decision.question}</pre>
      {answer.isError ? <ErrorNote>The answer could not be sent.</ErrorNote> : null}
      <form
        className="flex flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          if (text.trim() !== "") answer.mutate({ id: decision.id, answer: text.trim() });
        }}
      >
        <input
          aria-label="Your answer"
          className="min-w-0 flex-1 rounded-sm border border-border bg-transparent px-2 text-sm"
          value={text}
          onChange={(event) => setText(event.target.value)}
        />
        <Button type="submit" disabled={answer.isPending || text.trim() === ""}>
          Answer
        </Button>
        {files === null ? null : (
          <Button
            variant="primary"
            disabled={answer.isPending}
            onClick={() => answer.mutate({ id: decision.id, answer: "widen", widen_paths: files })}
          >
            Authorize
          </Button>
        )}
      </form>
    </div>
  );
}

/** One real instance: values and actions, no prose. */
export function NodePanel({
  node,
  runs,
  machine,
  observed = null,
  onViewDiff,
}: {
  node: TreeNodeModel;
  /** The node's own runs; absent when the tree journal names none. */
  runs?: NodeRuns;
  machine: StateMachine | null;
  /** Branch states seen in this project's data; `null` when that is not known. */
  observed?: readonly string[] | null;
  onViewDiff: (branch: string) => void;
}) {
  const branch = node.branch;
  // The cause is in the step word; the longer reason behind it stays in the tip.
  const why = node.wait === "pending start" ? node.waitDetail : (branch?.park?.reason ?? null);
  return (
    <section aria-label={`Node ${node.label}`} className="flex flex-col gap-2 border-t border-border pt-3">
      <div className="flex flex-wrap items-baseline gap-3 text-sm">
        <span className="font-mono">{node.label}</span>
        <span>{stepWord(node)}</span>
        {why ? <Tip name="Why" tip={why} /> : null}
        {node.ladder === null ? null : <span>{ladderLine(node.ladder)}</span>}
        {runs === undefined || runs.closed === 0 ? null : (
          <Tip tip="Measured spend of this node's own ended runs. Child nodes are not included.">
            <span className="text-xs text-text-faint">
              {composeCost({ runs: runs.closed, usd: runs.usd, unmeasured_runs: 0 })}
            </span>
          </Tip>
        )}
        {runs === undefined || runs.open.length === 0 ? null : <NodeStop label={node.label} runIds={runs.open} />}
        <Link to="/operation" search={{ layer: "agents" }} className="text-xs underline">
          Agent sessions
        </Link>
        {branch === null ? null : <Button onClick={() => onViewDiff(branch.name)}>View diff</Button>}
      </div>
      {node.decision === null ? null : <ParkedQuestion key={node.decision.id} decision={node.decision} />}
      {branch === null ? null : machine === null ? (
        <p className="text-xs text-text-faint">State machine not extracted</p>
      ) : (
        <BranchMachine machine={machine} current={branch.state} observed={observed} />
      )}
    </section>
  );
}
