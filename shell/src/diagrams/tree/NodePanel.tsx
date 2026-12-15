import { useState } from "react";
import { Link } from "@tanstack/react-router";
import { fenceParkFiles, useAnswerOwnerDecision } from "../../data/owner-decisions";
import type { StateMachine } from "../../data/project-states";
import { Button, Disclosure, ErrorNote } from "../../ui";
import { BranchMachine } from "./BranchMachine";
import type { OpenDecision } from "./data";
import { ladderLine, type TreeNodeModel } from "./model";

/** The parked question, answered in place: the Trees page's answer flow, plus a free answer. */
function ParkedQuestion({ decision }: { decision: OpenDecision }) {
  const answer = useAnswerOwnerDecision();
  const [text, setText] = useState("");
  const files = fenceParkFiles(decision.question);
  return (
    <div className="flex flex-col gap-2">
      <Disclosure label="Question">
        <pre className="whitespace-pre-wrap text-sm">{decision.question}</pre>
      </Disclosure>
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
  machine,
  onViewDiff,
}: {
  node: TreeNodeModel;
  machine: StateMachine | null;
  onViewDiff: (branch: string) => void;
}) {
  const branch = node.branch;
  return (
    <section aria-label={`Node ${node.label}`} className="flex flex-col gap-2 border-t border-border pt-3">
      <div className="flex flex-wrap items-baseline gap-3 text-sm">
        <span className="font-mono">{node.label}</span>
        <span>{node.word}</span>
        {node.waitDetail === null ? null : <span className="text-text-muted">{node.waitDetail}</span>}
        {node.ladder === null ? null : <span>{ladderLine(node.ladder)}</span>}
        <Link to="/fleet" className="text-xs underline">
          Fleet
        </Link>
        {branch === null ? null : <Button onClick={() => onViewDiff(branch.name)}>View diff</Button>}
      </div>
      {node.decision === null ? null : <ParkedQuestion key={node.decision.id} decision={node.decision} />}
      {branch === null ? null : machine === null ? (
        <p className="text-xs text-text-faint">State machine not extracted</p>
      ) : (
        <BranchMachine machine={machine} current={branch.state} />
      )}
    </section>
  );
}
