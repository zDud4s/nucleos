import { createContext, useContext, useId, useState, type ReactNode } from "react";
import { Tip } from "./Tip";

export interface QuietProps {
  /** What is there, in the fewest words that are still true. It sits on the heading's line. */
  says: string;
  /** The paragraph this replaces — the reason the absence is a state and not a gap. */
  children?: ReactNode;
  /** The one gesture that would fill the space, when there is one. It stays visible. */
  action?: ReactNode;
  /**
   * Announce the line when it appears, because it is the answer to something the
   * reader just did.
   *
   * `role="status"` is polite: it waits for a pause rather than interrupting,
   * which is right for "that provider is unavailable" arriving after a search.
   * Off by default — a page that opens with seven quiet panels must not announce
   * seven absences on load.
   */
  announce?: boolean;
  /**
   * One plain muted line, for the empty `<p>` a list or a cell draws where there is no heading
   * to share a row with.
   *
   * Drawn as a `<p class="ui-quiet-compact">` and NOT as `.ui-quiet`, which is what
   * `.ui-section:has(> .ui-quiet)` keys on to pull a section's heading onto the line: a compact
   * line inside a section must not reflow the section. There is no "why?" disclosure — `children`
   * follow `says` in the same paragraph, and `action` sits after them, all inline. Off by default.
   */
  compact?: boolean;
}

/**
 * Whether the reasoning opens as a tip beside the ⓘ instead of a paragraph under the line.
 *
 * A paragraph unfolding inside a grouped row pushes the whole group down. Under this context the
 * reasoning floats over the page on hover or focus, and a press pins it (what keyboard and touch
 * use). Off by default: other screens keep the inline disclosure.
 */
export const QuietTips = createContext(false);

/**
 * A section with nothing to report, in one line, with the reasoning one click away.
 *
 * {@link Teach} is the same instinct for an empty list somebody arrived at to act on; a quiet
 * section of a page with several of them must not make the page longer the emptier it is.
 *
 * **The reasoning is kept rather than cut.** "Nothing declared yet" alone reads as a list that
 * failed to load; the sentence saying a command is *declared* and never detected makes the
 * emptiness a decision. One click for whoever wants it, no pixels for whoever does not.
 *
 * An `action` is not put behind the disclosure: it is the gesture that would fill the space.
 */
export function Quiet({ says, children, action, announce, compact }: QuietProps) {
  const [why, setWhy] = useState(false);
  const tips = useContext(QuietTips);
  // The line beside the `why?` button is the accessible description: it is what the section says.
  const saidId = useId();
  const whyId = useId();

  const ask =
    children === undefined ? null : (
      <button
        type="button"
        className="ui-quiet-ask"
        aria-expanded={why}
        aria-controls={whyId}
        aria-describedby={saidId}
        onClick={() => setWhy(!why)}
      >
        {why ? "Less" : "Why?"}
      </button>
    );

  if (compact === true) {
    return (
      <p className="ui-quiet-compact" role={announce === true ? "status" : undefined}>
        {says}
        {children === undefined ? null : <> {children}</>}
        {action === undefined ? null : <span className="ui-quiet-action">{action}</span>}
      </p>
    );
  }

  if (tips && children !== undefined) {
    return (
      <div className="ui-quiet" role={announce === true ? "status" : undefined}>
        <p id={saidId}>{says}</p>
        {/* The shared tip owns hover, focus, touch and Escape; this keeps the "why?" button. */}
        <Tip tip={children} className="ui-quiet-anchor">
          {({ tipId, pinned, toggle }) => (
            <button
              type="button"
              className="ui-quiet-ask"
              aria-expanded={pinned}
              aria-controls={tipId}
              aria-describedby={saidId}
              onClick={toggle}
            >
              {pinned ? "Less" : "Why?"}
            </button>
          )}
        </Tip>
        {action === undefined ? null : <div className="ui-quiet-action">{action}</div>}
      </div>
    );
  }

  return (
    <div className="ui-quiet" role={announce === true ? "status" : undefined}>
      <p id={saidId}>{says}</p>
      {ask}
      {action === undefined ? null : <div className="ui-quiet-action">{action}</div>}
      {children === undefined ? null : (
        // The ELEMENT is always here so `aria-controls` resolves; the CHILDREN are not, so
        // the reasoning still costs no pixels and no DOM until it is asked for. Prose behind
        // `hidden` would still be seen by RTL's `queryByText` and defeat the tests.
        <div className="ui-quiet-why" id={whyId} hidden={!why}>
          {why ? children : null}
        </div>
      )}
    </div>
  );
}
