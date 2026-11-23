import type { CSSProperties, ElementType, ReactNode } from "react";
import "./player-card.css";

/**
 * One stat of a {@link PlayerCard}: a 2-3 letter label and a value.
 *
 * `title` is the label spelled out, for the pointer and for assistive tech.
 */
export interface PlayerStat {
  label: string;
  title: string;
  value: ReactNode;
  /** Spans both columns: for a value that is a word rather than a figure. */
  wide?: boolean;
}

export interface PlayerCardProps {
  /** The element: `li` inside a list, `article` on its own. */
  as?: ElementType;
  /** 0 to 2. A frame that grows with the figure; it is a weight, never a hue of its own. */
  tier?: 0 | 1 | 2;
  /** A state's tone for the frame (`active`, `pending`, `danger`), when the card stands for a state. */
  tone?: "active" | "pending" | "danger";
  /** The headline figure, top left. A real number, never an invented rating. */
  overall: ReactNode;
  /** What the figure is, in the role code under it. */
  code: string;
  /** The avatar or emblem, upper middle. */
  art: ReactNode;
  /** The name, on the band. */
  name: ReactNode;
  /** One line under the band. */
  sub?: ReactNode;
  /** Top-right corner: a menu, a mark. */
  corner?: ReactNode;
  stats: readonly PlayerStat[];
  /** Whatever sits under the stats: gauges, forms, a primary action. */
  children?: ReactNode;
  /** A larger card, for the hero of a detail page. */
  size?: "grid" | "hero";
  /** The whole card is a link target: the card lifts on hover. */
  interactive?: boolean;
  className?: string;
  "aria-label"?: string;
  style?: CSSProperties;
}

/**
 * A portrait card in the manner of a collectible: a headline figure and its code at the top left,
 * a large emblem above the middle, the name on a band, and a small grid of stats underneath.
 *
 * The frame is built from the border and surface tokens only. Its tier thickens the line and
 * raises the inner light; a tone, where the card stands for a state, borrows that state's own
 * border. Cyan is not used: it belongs to links and the current location.
 */
export function PlayerCard({
  as: Element = "div",
  tier = 0,
  tone,
  overall,
  code,
  art,
  name,
  sub,
  corner,
  stats,
  children,
  size = "grid",
  interactive = false,
  className,
  style,
  "aria-label": ariaLabel,
}: PlayerCardProps) {
  const classes = [
    "ui-pcard",
    size === "hero" ? "ui-pcard-hero" : undefined,
    interactive ? "ui-pcard-live" : undefined,
    className,
  ]
    .filter((c) => c !== undefined)
    .join(" ");
  return (
    <Element className={classes} data-tier={tier} data-tone={tone} aria-label={ariaLabel} style={style}>
      <div className="ui-pcard-top">
        <div className="ui-pcard-rating">
          <span className="ui-pcard-overall">{overall}</span>
          <span className="ui-pcard-code">{code}</span>
        </div>
        {corner === undefined ? null : <div className="ui-pcard-corner">{corner}</div>}
        <div className="ui-pcard-art">{art}</div>
      </div>
      <div className="ui-pcard-band">{name}</div>
      {sub === undefined ? null : <div className="ui-pcard-sub">{sub}</div>}
      <dl className="ui-pcard-stats">
        {stats.map((stat) => (
          <div key={stat.label} className={stat.wide === true ? "ui-pcard-stat ui-pcard-stat-wide" : "ui-pcard-stat"}>
            <dt title={stat.title}>
              <abbr title={stat.title}>{stat.label}</abbr>
            </dt>
            <dd>{stat.value}</dd>
          </div>
        ))}
      </dl>
      {children === undefined ? null : <div className="ui-pcard-extra">{children}</div>}
    </Element>
  );
}
