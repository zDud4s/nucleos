import type { ReactNode } from "react";
import { motion } from "motion/react";
import { rowMotion } from "../lib/motion";

export interface RowsProps {
  /**
   * What the column is a list of, as the `ul`'s accessible name.
   *
   * Required: a hairline-ruled column has no visible heading and a rule is not announced, so
   * without the label a screen reader gets "list, 40 items" and no answer to *of what*.
   */
  label: string;
  /**
   * `ol` when the ordering is part of what the list says — a numbered sequence,
   * a chain of steps. `ul` otherwise, which is nearly always.
   */
  as?: "ul" | "ol";
  /**
   * A page's own modifier on the list — a grid, a width, a margin on the column.
   *
   * For placing the column, never for restating its ground, border or radius: those three
   * are the hairline mechanism, and re-answering one of them deletes rules.
   */
  className?: string;
  /** {@link Row} elements. Anything else and the ground shows through. */
  children: ReactNode;
}

export interface RowProps {
  /**
   * How the row arranges its own parts.
   *
   * `stack` (the default) puts them on separate lines; `line` puts them on one baseline.
   *
   * An axis and not a `className`, deliberately: see the note on the fill below.
   */
  layout?: "stack" | "line";
  /**
   * This is the one — the row you are on, or the row selected.
   *
   * The narrow exception to this component taking no styling from its caller.
   * `.ui-current` is an inset shadow on the leading edge and touches nothing the
   * row owns, least of all the `background` that keeps the hairline gap from
   * showing through; see its comment in `ui.css`.
   */
  current?: boolean;
  /**
   * Above a handful, the list is being *worked* rather than read, and the row's
   * padding comes in (`.ui-rows-row-dense`). Nothing else changes: the tenth row
   * staying on the same screen as the first is what stops a queue being abandoned
   * halfway.
   */
  dense?: boolean;
  /**
   * A page's own modifier for what is INSIDE the row — its grid tracks, its
   * alignment, a hook a test reaches for.
   *
   * Under the same protest as {@link Inset}'s: never `background`, `padding` or
   * `border`. The fill is what keeps the hairline gap from showing through, so a
   * page that overrides it knocks a rule out of the column rather than restyling
   * a row. A row marked out from its siblings says so with `current`, never with
   * a class of its own.
   */
  className?: string;
  /**
   * For a live-polled list: a row that arrives fades its contents in (the row itself stays opaque,
   * see `rowMotion`); a row that leaves goes at once. Put the rows, keyed, inside an
   * `AnimatePresence initial={false}` so the first render arrives still. Off by default: a static
   * list owes nobody an animation.
   */
  animated?: boolean;
  children: ReactNode;
}

/**
 * A column read by scanning down it, not by picking items out of it.
 *
 * The pair with {@link Inset}: the app's two ways to present a collection, picked by whether the
 * reader scans the column or reaches into it. Fifty bordered boxes stacked vertically read as a
 * pile, not a list.
 *
 * **It is a list and it stays a list:** `.ui-rows` already resets `list-style` and padding.
 * `as` is `ul` or `ol` (an `ol` when ordinals are content), never `div`.
 *
 * **A pair and not one component with a `rows` array:** the pages render rows out of unrelated
 * payloads with their own head lines, empty cases and actions. {@link Row} paints its own
 * background because the rules are a 1px `gap` over a `--border` ground, so a row that forgets
 * its fill is see-through; a caller must not have to remember that.
 */
export function Rows({ label, as = "ul", className, children }: RowsProps) {
  const Element = as;
  return (
    <Element className={className === undefined ? "ui-rows" : `ui-rows ${className}`} aria-label={label}>
      {children}
    </Element>
  );
}

/**
 * One line of a {@link Rows}.
 *
 * Stacks its children with `--space-1`: a row that wants more air can add it, but a row that
 * wants less cannot take it back.
 *
 * The fill it paints is what keeps the ground from showing through, so a page overriding
 * `background` here would knock a rule out of the column. `className` exists with the narrow
 * brief its doc gives; `layout`, `current` and `dense` are the way to say the things the shared
 * layer owns.
 */
export function Row({ layout = "stack", current, dense, className, animated, children }: RowProps) {
  const classes = [
    "ui-rows-row",
    layout === "line" ? "ui-rows-row-line" : undefined,
    dense === true ? "ui-rows-row-dense" : undefined,
    current === true ? "ui-current" : undefined,
    className,
  ]
    .filter((c) => c !== undefined)
    .join(" ");
  if (animated === true) {
    return (
      <motion.li className={classes} data-motion="" {...rowMotion}>
        {children}
      </motion.li>
    );
  }
  return <li className={classes}>{children}</li>;
}
