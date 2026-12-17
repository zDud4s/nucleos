import { useCallback, useMemo, useRef, useState, type ReactNode } from "react";
import { Button, Kbd, type UndoToast } from "../../ui";
import type { WaitingItem } from "../../data/waiting-items";
import "./waiting-review.css";

/** The glow's tone; the same mapping as Detail's masthead tile. */
function toneOf(item: WaitingItem): "danger" | "accent" | "info" | "neutral" {
  if (item.type === "gate_red") return "danger";
  if (item.category === "approvals") return "accent";
  if (item.category === "decisions") return "info";
  return "neutral";
}

interface ReviewState {
  /** The ids the pass walks, fixed when it starts. */
  queue: string[];
  /** Where to look from: the first item still waiting at or after it is the one on screen. */
  pos: number;
  /** What was done to each id in this pass, for the end summary. */
  verbs: Record<string, string>;
}

/**
 * The Review pass over a fixed queue of ids. An id is "handled" while it is absent from `items`
 * (acted on, or resolved elsewhere), so an undo or a failed POST brings it back with no bookkeeping.
 * `show` is the undo toast's, wrapped so that undoing also returns to the undone item.
 */
export function useReview(items: readonly WaitingItem[], show: UndoToast["show"]) {
  const [state, setState] = useState<ReviewState | null>(null);
  const live = useMemo(() => new Set(items.map((i) => i.id)), [items]);
  const lastActed = useRef<string | null>(null);

  let at = 0;
  if (state !== null) {
    at = state.queue.findIndex((id, n) => n >= state.pos && live.has(id));
    if (at < 0) at = state.queue.length;
  }
  const current = state === null ? undefined : items.find((i) => i.id === state.queue[at]);

  const showAndReturn = useCallback<UndoToast["show"]>(
    (toast) => {
      const id = lastActed.current;
      show({
        ...toast,
        onUndo: () => {
          toast.onUndo?.();
          setState((s) => {
            const n = s === null || id === null ? -1 : s.queue.indexOf(id);
            return s === null || n < 0 ? s : { ...s, pos: n };
          });
        },
      });
    },
    [show],
  );

  const start = useCallback((queue: string[]) => {
    lastActed.current = null;
    setState({ queue, pos: 0, verbs: {} });
  }, []);

  const stop = useCallback(() => setState(null), []);

  /** Call before the mutation commits: the toast it opens belongs to `id`. */
  const record = useCallback((id: string, verb: string) => {
    lastActed.current = id;
    setState((s) => {
      if (s === null) return s;
      const n = s.queue.indexOf(id);
      return { ...s, pos: n < 0 ? s.pos : n, verbs: { ...s.verbs, [id]: verb } };
    });
  }, []);

  /** K forward (may run past the end), J back (holds at the first); both pass over handled items. */
  const move = useCallback(
    (by: 1 | -1) => {
      setState((s) => {
        if (s === null) return s;
        let n = at + by;
        while (n >= 0 && n < s.queue.length && !live.has(s.queue[n])) n += by;
        return n < 0 ? s : { ...s, pos: n };
      });
    },
    [at, live],
  );

  const reviewSkipped = useCallback(() => {
    setState((s) => (s === null ? s : { queue: s.queue.filter((id) => live.has(id)), pos: 0, verbs: {} }));
  }, [live]);

  return {
    active: state !== null,
    queue: state?.queue ?? [],
    verbs: state?.verbs ?? {},
    at,
    live,
    current,
    show: showAndReturn,
    start,
    stop,
    record,
    move,
    reviewSkipped,
  };
}

function countVerbs(queue: string[], live: ReadonlySet<string>, verbs: Record<string, string>): [string, number][] {
  const counts = new Map<string, number>();
  for (const id of queue) {
    const verb = verbs[id]?.toLowerCase();
    if (verb !== undefined && !live.has(id)) counts.set(verb, (counts.get(verb) ?? 0) + 1);
  }
  return [...counts];
}

export interface ReviewProps {
  review: ReturnType<typeof useReview>;
  /** Esc and "Back to inbox" while an item is on screen: the inbox opens on that item. */
  onExit: () => void;
  /** The current item's detail. */
  detail: ReactNode;
  /** The current item's action bar. */
  actions: ReactNode;
}

/** One item at a time, in a centred column: the same detail and the same slot bar as the inbox. */
export function Review({ review, onExit, detail, actions }: ReviewProps): ReactNode {
  const { queue, at, live, verbs, current } = review;
  const finished = current === undefined;
  const left = queue.filter((id) => live.has(id)).length;

  return (
    <div className="wp-review" data-tone={current ? toneOf(current) : undefined}>
      <h1 className="wp-sr">Waiting, review</h1>
      {finished ? (
        <div className="wp-clear">
          <h2>{left > 0 ? "Review done" : "All clear"}</h2>
          <div className="wp-summary">
            {countVerbs(queue, live, verbs).map(([verb, n]) => (
              <span key={verb}>
                <b>{n}</b> {verb}
              </span>
            ))}
            {left > 0 && (
              <span>
                <b>{left}</b> skipped
              </span>
            )}
          </div>
          <div className="wp-clear-actions">
            {left > 0 && (
              <Button variant="primary" onClick={review.reviewSkipped}>
                Review skipped
              </Button>
            )}
            <Button variant={left > 0 ? "ghost" : "primary"} onClick={review.stop}>
              Back to inbox
            </Button>
          </div>
        </div>
      ) : (
        <>
          <div className="wp-rtop">
            <Button variant="quiet" onClick={onExit}>
              Back to inbox <Kbd>Esc</Kbd>
            </Button>
            <ol
              className="wp-pips"
              role="progressbar"
              aria-label="Handled"
              aria-valuemin={0}
              aria-valuemax={queue.length}
              aria-valuenow={queue.length - left}
            >
              {queue.map((id, n) => (
                <li key={id} data-s={!live.has(id) ? "done" : n === at ? "now" : "todo"} />
              ))}
            </ol>
            <span className="wp-rcount">
              <b>{at + 1}</b> of {queue.length}
            </span>
          </div>
          <div className="wp-rcard">{detail}</div>
          {actions}
        </>
      )}
    </div>
  );
}
