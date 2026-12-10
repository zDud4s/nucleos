import type { ReactNode } from "react";

export interface SectionTitleProps {
  /**
   * The heading rank. `3` when it sits under a region or panel that already
   * spends the `h2`, which is the common case for this component.
   */
  level?: 2 | 3;
  children: ReactNode;
}

/**
 * A heading at the section rank, and nothing else.
 *
 * {@link Section} is the fuller thing: a heading *plus* the labelled region it
 * names, which is right when the two are the same words. Headings across `project/` sit inside
 * regions whose accessible name deliberately differs from the visible heading (`The triager`,
 * `Your stamps`, ...), and tests query by those region names, so adopting `Section` there would
 * rename or duplicate a landmark.
 *
 * So the rank is available on its own (display face, `--tracking-wider`, `.ui-section-title`);
 * the decision about landmarks stays with the page.
 */
export function SectionTitle({ level = 3, children }: SectionTitleProps) {
  const Heading = level === 3 ? "h3" : "h2";
  return <Heading className="ui-section-title">{children}</Heading>;
}
