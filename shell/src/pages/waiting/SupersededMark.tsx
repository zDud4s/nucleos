import type { ReactNode } from "react";
import { Tip } from "../../ui";
import type { WaitingItem } from "../../data/waiting-items";

export interface SupersededSuggestion {
  suggestion: string;
  quote: string;
}

function text(v: unknown): string {
  return typeof v === "string" ? v : "";
}

/**
 * The SUPERSEDED suggestion a spec question carries, if any. The field comes from the daemon's
 * rule wiring and its name is not fixed yet, so it is read defensively: absent, empty or of
 * another shape is no marker.
 */
export function supersededOf(item: unknown): SupersededSuggestion | null {
  if (typeof item !== "object" || item === null) return null;
  const row = item as Record<string, unknown>;
  const raw = row.superseded_suggestion ?? row.superseded;
  if (typeof raw === "string") {
    return raw === "" ? null : { suggestion: raw, quote: "" };
  }
  if (typeof raw !== "object" || raw === null) return null;
  const o = raw as Record<string, unknown>;
  const suggestion = text(o.suggestion) || text(o.answer) || text(o.value);
  const quote = text(o.quote);
  if (suggestion === "" && quote === "") return null;
  return { suggestion, quote };
}

/** A discreet mark after the question; the suggestion and its quote open on demand. */
export function SupersededMark({ item }: { item: WaitingItem }): ReactNode {
  const s = supersededOf(item);
  if (s === null) return null;
  return (
    <Tip
      name="Superseded"
      tip={
        <>
          {s.suggestion !== "" && <span>{s.suggestion}</span>}
          {s.quote !== "" && <q>{s.quote}</q>}
        </>
      }
    />
  );
}
