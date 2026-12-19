// Owner decisions, questions and approvals of this node, answered in free text without leaving the page.
// The same hook `/waiting` uses (`useAnswerOwnerDecision`); /waiting stays its own page.
import { useState } from "react";
import { isAnswerable, useAnswerOwnerDecision, useOwnerDecisions, type OwnerDecision } from "../../data/owner-decisions";
import { Button, ErrorNote } from "../../ui";
import { Section } from "./Ring";

function One({ decision }: { decision: OwnerDecision }) {
  const answer = useAnswerOwnerDecision();
  const [text, setText] = useState("");
  return (
    <form
      className="flex flex-col gap-1"
      onSubmit={(event) => {
        event.preventDefault();
        if (text.trim() !== "") answer.mutate({ id: decision.id, answer: text.trim() });
      }}
    >
      <p className="break-words whitespace-pre-wrap">{decision.question}</p>
      <textarea
        aria-label="Your answer"
        className="rounded border border-current/30 bg-transparent p-1"
        rows={2}
        value={text}
        onChange={(event) => setText(event.target.value)}
      />
      <span className="flex items-center gap-2">
        <Button type="submit" disabled={answer.isPending || text.trim() === ""}>
          Answer
        </Button>
        {answer.isError && <ErrorNote>Not sent.</ErrorNote>}
      </span>
    </form>
  );
}

export function AnswerPanel({ nodeId }: { nodeId: string }) {
  const decisions = useOwnerDecisions();
  const mine = (decisions.data ?? []).filter((d) => d.node_id === nodeId && isAnswerable(d));
  if (mine.length === 0) return null;
  return (
    <Section title="Answer" count={mine.length}>
      {mine.map((decision) => (
        <One key={decision.id} decision={decision} />
      ))}
    </Section>
  );
}
