import { Inbox } from "lucide-react";
import { answerableCount, useOwnerDecisions } from "../data/owner-decisions";
import { badgeCount } from "./badge-count";

/** Whole minutes/hours/days since `at`, as short text. Empty when `at` does not parse. */
export function ageOf(at: string, now: number = Date.now()): string {
  const then = Date.parse(at);
  if (Number.isNaN(then)) return "";
  const minutes = Math.max(0, Math.floor((now - then) / 60000));
  if (minutes < 60) return `${minutes}m`;
  if (minutes < 60 * 24) return `${Math.floor(minutes / 60)}h`;
  return `${Math.floor(minutes / (60 * 24))}d`;
}

/**
 * The owner decisions badge: a button in the persistent chrome with the count of answerable
 * decisions that are open. Closed and auto-answered ones are never counted. A click goes to the
 * Decisions section of Waiting (`onOpen`), where they are read and answered.
 */
export function OwnerDecisionsInbox({ onOpen }: { onOpen: () => void }) {
  const decisions = useOwnerDecisions();
  const count = answerableCount(decisions.data);
  const name = count === undefined || count === 0 ? "Decisions" : `Decisions, ${count} waiting`;

  return (
    // A boxed mark like System and Notifications: the word lives in the name and the title.
    <button
      type="button"
      className="app-notify"
      aria-label={name}
      title={name}
      onClick={onOpen}
    >
      <Inbox className="app-notify-glyph" strokeWidth={1.5} aria-hidden="true" />
      <span className="app-notify-label">Decisions</span>
      {count !== undefined && count > 0 ? (
        <span className="app-notify-count" aria-hidden="true">
          {badgeCount(count)}
        </span>
      ) : null}
    </button>
  );
}
