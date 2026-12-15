import { useMemo, type ReactNode } from "react";
import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { apiFetch } from "../data/client";
import { keys } from "../data/keys";
import { registerPrefetcher } from "../lib/prefetch";
import { PageHeader, Tip, usePaletteGroup } from "../ui";
import { CompactSection, useWaitingQueues } from "./waiting/compact";
import type { QueueText } from "./waiting/shared";
import { WaitingProto } from "./waiting/WaitingProto";
import "./waiting.css";

// Hovering the rail link warms the shared count the page's headline starts from. The
// per-queue lists are polled by their own hooks, which own their keys and shapes.
registerPrefetcher("/waiting", (qc) =>
  qc.prefetchQuery({ queryKey: keys.waiting.count, queryFn: () => apiFetch("/waiting/count"), staleTime: 5_000 }),
);

/**
 * Waiting — the one place a decision is asked for, whatever asked for it.
 *
 * The page is every queue at once, each as a short summary: its title and total, the few most
 * urgent items one line each, and a way to the queue in full (`/waiting/$queue`, `WaitingQueue`),
 * which is where the cards are and where a decision is made. A summary is a map, not a place to
 * act, so the whole page fits on one screen and no queue (the git queue last of all) hides below
 * the fold behind another queue's cards. `data/waiting.ts` carries the table of which route
 * serves which queue; `waiting/compact.tsx` reads them all once for both pages.
 *
 * The queues are in the design's order with the filled ones first, and the empty ones are one
 * line at the bottom. `?project=` narrows every queue that carries a project, here and on the
 * queue page it links to.
 */

/** The one filter this page's location carries. Empty and absent are the same claim. */
export function validateWaitingSearch(search: Record<string, unknown>) {
  const raw = search.project;
  return { project: typeof raw === "string" && raw !== "" ? raw : undefined };
}

export function Waiting() {
  const { project } = useSearch({ strict: false }) as { project?: string };
  const navigate = useNavigate();
  const { queues, decisions } = useWaitingQueues(project);

  // `rows` decides whether a queue is *empty* (answered, nothing in it) as opposed to not answered
  // yet, which is neither filled nor quiet. `filter` keeps the design's order within each group.
  // A queue that could not be read at all is shown too, so a failure is not mistaken for quiet.
  const filled = queues.filter((entry) => has(entry.rows) || (entry.rows === undefined && entry.view.error !== null));
  const quiet = queues
    .filter((entry) => entry.rows !== undefined && entry.rows.length === 0)
    .map((entry) => entry.queue);

  // Palette actions: open a queue that has something in it, at the same address its header links to.
  const paletteGroup = useMemo(
    () => {
      if (filled.length === 0) return null;
      const items = filled.map((entry) => ({
        id: `waiting.jump.${entry.queue.id}`,
        label: `Open ${entry.queue.title}`,
        match: `waiting open go to ${entry.queue.title}`,
        hint: String(entry.rows?.length ?? 0),
        run: () =>
          void navigate({
            to: "/waiting/$queue",
            params: { queue: entry.key },
            search: project === undefined ? {} : { project },
          }),
      }));
      return { id: "waiting", heading: "Waiting", items };
    },
    // `filled` is rebuilt every render; its content is what matters.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [filled.map((entry) => `${entry.key}:${entry.rows?.length ?? 0}`).join("|"), project, navigate],
  );
  usePaletteGroup(paletteGroup);

  return (
    <>
      <PageHeader title="Waiting" headline={headlineFor(decisions)} />

      {project !== undefined ? (
        <p className="waiting-narrowed" role="status">
          Only {project}. <Link to="/waiting">Show everything</Link>
        </p>
      ) : null}

      <WaitingProto project={project} />

      <div className="waiting-compact-grid">
        {filled.map((entry) => (
          <CompactSection
            key={entry.key}
            queueKey={entry.key}
            queue={entry.queue}
            view={entry.view}
            rows={entry.rows ?? []}
            project={project}
          />
        ))}
      </div>
      <NothingWaiting queues={quiet} />
    </>
  );
}

/**
 * The queues with nothing in them, as one line.
 *
 * An empty queue is the *normal* state of this page. What an absence needs is to be a fact and
 * not a gap, so the names are one sentence and the reasoning behind each rides on its name: a
 * `Tip`, shown on hover, focus or press, closed by Escape, and read out as the name's description.
 */
function NothingWaiting({ queues }: { queues: QueueText[] }) {
  if (queues.length === 0) return null;
  return (
    <p className="waiting-quiet-line">
      Nothing waiting in:{" "}
      {queues.map((queue, index) => (
        <span key={queue.title}>
          {index > 0 && ", "}
          {/* `persist` keeps the text in the document while closed. */}
          <Tip className="waiting-quiet-name" tip={queue.why} persist>
            {queue.title}
          </Tip>
        </span>
      ))}
    </p>
  );
}

/** Whether a list has anything in it. `undefined` — not answered yet — is not "filled". */
function has(rows: unknown[] | undefined): boolean {
  return (rows?.length ?? 0) > 0;
}

/**
 * One derived sentence about the queue.
 *
 * Only decisions are counted, and only decisions are said: records the night settled live on
 * the Autopilot page, so a quiet morning does not read as a page with something on it.
 */
function headlineFor(decisions: number | undefined): ReactNode {
  if (decisions === undefined) return undefined;
  if (decisions === 0) return "nothing is waiting on a decision";
  // The system's awaiting tone, so the one count that asks for a person is not neutral.
  return <span className="ui-awaiting">{decisions} waiting on a decision</span>;
}
