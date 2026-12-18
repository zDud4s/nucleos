import type { ReactNode } from "react";
import { Button, Tip } from "../../ui";
import { useAutoClosedDecisions, useReopenOwnerDecision, type OwnerDecision } from "../../data/owner-decisions";
import "./waiting-actions.css";

/** The first line of the question: the full text can be a long log. */
export function titleOf(d: OwnerDecision): string {
  const line = d.question.split("\n").find((l) => l.trim() !== "");
  return (line ?? d.subject_title ?? d.id).trim();
}

/** The "Fechadas automaticamente" filter: title, value and Reopen; the quote waits behind a Tip. */
export function AutoClosed(): ReactNode {
  const closed = useAutoClosedDecisions();
  const reopen = useReopenOwnerDecision();
  const rows = closed.data ?? [];
  return (
    <div className="wp-handled" data-slot="auto-closed">
      <ul className="wp-handled-list" aria-label="Fechadas automaticamente">
        {rows.map((d) => (
          <li key={d.id}>
            <span className="wp-handled-title" title={titleOf(d)}>
              {titleOf(d)}
            </span>
            <span className="wp-handled-verb">{d.answer ?? d.proposed_answer ?? ""}</span>
            {d.citation !== null && (
              <Tip
                name="Citação"
                tip={
                  <>
                    {d.citation.section !== "" && <span>{d.citation.section}</span>}
                    <q>{d.citation.quote}</q>
                  </>
                }
              />
            )}
            <Button variant="link" onClick={() => reopen.mutate(d.id)}>
              Reopen
            </Button>
          </li>
        ))}
      </ul>
      {reopen.error ? <p role="alert">{reopen.error.message}</p> : null}
    </div>
  );
}
