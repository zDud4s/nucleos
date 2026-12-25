import type { ReactNode } from "react";
import { Button, Disclosure } from "../../ui";
import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "../../data/client";
import { keys } from "../../data/keys";
import { POLL } from "../../data/poll";
import { parseOwnerDecision, useReopenOwnerDecision, type OwnerDecision } from "../../data/owner-decisions";
import "./waiting-actions.css";

/** The rules whose closures the filter lists; hand-closed items carry no `rule:` closer. */
export const AUTO_CLOSE_RULES: readonly string[] = [
  "rule:answered_in_spec",
  "rule:inherited_point",
  "rule:extractor_error",
];

/** Rule-closed spec questions, newest closure first. Reuses `closed_by` of GET /decisions. */
function useAutoClosedDecisions() {
  return useQuery({
    queryKey: keys.ownerDecisions.autoClosed,
    queryFn: async () => {
      const lists = await Promise.all(
        AUTO_CLOSE_RULES.map((rule) => apiFetch<Parameters<typeof parseOwnerDecision>[0][]>(`/decisions?closed_by=${rule}`)),
      );
      return lists
        .flat()
        .map(parseOwnerDecision)
        .filter((d) => d.closed_by !== null && AUTO_CLOSE_RULES.includes(d.closed_by))
        .sort((a, b) => (b.closed_at ?? b.at).localeCompare(a.closed_at ?? a.at));
    },
    refetchInterval: POLL.queue,
  });
}

/** The first line of the question: the full text can be a long log. */
export function titleOf(d: OwnerDecision): string {
  const line = d.question.split("\n").find((l) => l.trim() !== "");
  return (line ?? d.subject_title ?? d.id).trim();
}

/** The "Fechadas automaticamente" filter: title, value and Reabrir; citation and section wait behind a Disclosure. */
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
              <Disclosure label="Citação">
                {d.citation.section !== "" && <span>{d.citation.section}</span>}
                <q>{d.citation.quote}</q>
              </Disclosure>
            )}
            <Button variant="link" onClick={() => reopen.mutate(d.id)}>
              Reabrir
            </Button>
          </li>
        ))}
      </ul>
      {reopen.error ? <p role="alert">{reopen.error.message}</p> : null}
    </div>
  );
}
