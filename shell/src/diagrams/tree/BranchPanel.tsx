import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { fenceParkFiles, useAnswerOwnerDecision } from "../../data/owner-decisions";
import { Button, ErrorNote } from "../../ui";
import { MiniMachine } from "./MiniMachine";
import { WAIT_LABEL, type DiagramNode, type Question } from "./model";

/** What the picked node does not say inside the diagram. */
export function BranchPanel({
  node,
  projectId,
  cost,
}: {
  node: DiagramNode;
  projectId: string | null;
  cost: string;
}) {
  const isBranch = node.role !== "feature" && node.role !== "target";
  return (
    <section aria-label={`Branch ${node.name}`} className="flex flex-col gap-2 border-t border-border pt-3">
      <h3 className="font-mono text-sm">{node.name}</h3>
      {node.waits.length === 0 ? null : (
        <ul className="flex flex-col gap-1 text-sm" aria-label="Waits">
          {node.waits.map((wait) => (
            <li key={wait.kind} data-wait={wait.kind}>
              <span className="font-medium">{WAIT_LABEL[wait.kind]}</span>
              {wait.detail === null ? null : <span className="text-text-muted">: {wait.detail}</span>}
            </li>
          ))}
        </ul>
      )}
      {node.ladder === null ? null : <p className="text-sm">{node.ladder.text}</p>}
      <p className="text-xs text-text-faint">Tree cost: {cost}</p>
      {isBranch && node.state !== null ? (
        <MiniMachine projectId={projectId} current={node.state} hue={node.hue} />
      ) : null}
      {node.question === null ? null : <Answer question={node.question} />}
    </section>
  );
}

function Answer({ question }: { question: Question }) {
  const answer = useAnswerOwnerDecision();
  const client = useQueryClient();
  const [text, setText] = useState("");
  const files = fenceParkFiles(question.text);
  const refresh = { onSuccess: () => void client.invalidateQueries({ queryKey: ["trees"] }) };
  return (
    <form
      className="flex flex-col gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        if (text.trim() !== "") answer.mutate({ id: question.decisionId, answer: text.trim() }, refresh);
      }}
    >
      <pre className="whitespace-pre-wrap text-sm">{question.text}</pre>
      {answer.isError ? <ErrorNote>The answer could not be sent.</ErrorNote> : null}
      <input
        aria-label="Your answer"
        className="rounded-sm border border-border bg-transparent px-2 py-1 text-sm"
        value={text}
        onChange={(event) => setText(event.target.value)}
      />
      <div className="flex gap-2">
        <Button type="submit" variant="primary" disabled={answer.isPending || text.trim() === ""}>
          Send answer
        </Button>
        {files === null ? null : (
          <Button
            disabled={answer.isPending}
            onClick={() =>
              answer.mutate({ id: question.decisionId, answer: "widen", widen_paths: files }, refresh)
            }
          >
            Authorize
          </Button>
        )}
      </div>
    </form>
  );
}
