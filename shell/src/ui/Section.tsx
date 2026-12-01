import type { ReactNode } from "react";

export interface SectionProps {
  /** The heading, which is also the name this region answers to. */
  label: string;
  /**
   * The heading rank, when this section sits inside something that already has
   * one.
   *
   * Defaults to 2 (a direct child of the page). A prop because a component cannot see what is
   * above it, and a wrong rank is not cosmetic: a stream name inside a `Panel` titled "Stored
   * output" announced as an `h2` tells a screen reader the two are siblings.
   *
   * Two ranks and no more: a third would mean a section inside a section inside a section.
   */
  level?: 2 | 3;
  children: ReactNode;
}

/**
 * One panel of a page, under a heading that is also its name.
 *
 * The `aria-label` is not decoration: it is the handle a composition test grabs the page by, and
 * the same handle a screen reader uses. Protecting the structure somebody hears and the structure
 * somebody sees with one assertion is worth more than protecting either alone.
 *
 * **A section whose panel is quiet puts its heading and its body on one baseline**, and that lives
 * in `ui.css` as `:has(> .ui-quiet)` rather than as a prop here: whether a panel has anything to
 * say is a fact about the data the panel fetched, and two holders of one fact can disagree.
 */
export function Section({ label, level = 2, children }: SectionProps) {
  const Heading = level === 3 ? "h3" : "h2";
  return (
    <section aria-label={label} className="ui-section">
      <Heading className="ui-section-title">{label}</Heading>
      {children}
    </section>
  );
}
