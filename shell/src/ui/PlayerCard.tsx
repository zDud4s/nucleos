import type { CSSProperties, ElementType, ReactNode } from "react";
import "./player-card.css";

/**
 * One stat of a {@link PlayerCard}: a readable word label on the left and its value on the right.
 *
 * `title` is an optional longer explanation for the pointer.
 */
export interface PlayerStat {
  label: string;
  title?: string;
  value: ReactNode;
}

export interface PlayerCardProps {
  /** The element: `li` inside a list, `article` on its own. */
  as?: ElementType;
  /** 0 to 2. A frame that grows with the figure; it is a weight, never a hue of its own. */
  tier?: 0 | 1 | 2;
  /** A state's tone for the frame (`active`, `pending`, `paused`, `danger`), when the card stands for a state. */
  tone?: "active" | "pending" | "paused" | "danger";
  /** The engine's provider (`claude`, `codex`, `gemini`, anything else is the neutral local hue): washes the card background with a faint gradient. */
  provider?: string;
  /** Top left: a self-explanatory mark, such as the engine's logo. */
  mark?: ReactNode;
  /** An optional headline figure under the mark: a real number with a visible unit. */
  figure?: { value: ReactNode; unit: string };
  /** The avatar or emblem, upper middle. */
  art: ReactNode;
  /** The name, on the band. */
  name: ReactNode;
  /** One line under the band. */
  sub?: ReactNode;
  /** Top-right corner: a menu, a mark. */
  corner?: ReactNode;
  stats: readonly PlayerStat[];
  /** Whatever sits under the stats: gauges, forms. */
  children?: ReactNode;
  /** The footer row, pinned to the bottom of every card in the same place. */
  foot?: ReactNode;
  /** A larger card, for the hero of a detail page. */
  size?: "grid" | "hero";
  /** The whole card is a link target: the card lifts on hover. */
  interactive?: boolean;
  className?: string;
  "aria-label"?: string;
  style?: CSSProperties;
}

const PROVIDER_KEYS = ["claude", "codex", "gemini"];

/** The known houses keep their own key; any other engine shares the neutral one. */
function providerKey(provider: string | undefined): string | undefined {
  if (provider === undefined) return undefined;
  const key = provider.trim().toLowerCase();
  return PROVIDER_KEYS.includes(key) ? key : "local";
}

/**
 * A portrait card in the manner of a collectible: a mark and an optional figure with its unit at the top left,
 * a large emblem above the middle, the name on a band, and a small grid of stats underneath.
 *
 * The frame is built from the border and surface tokens only. Its tier thickens the line and
 * raises the inner light; a tone, where the card stands for a state, borrows that state's own
 * border. The frame never takes cyan; only the local engine's faint wash does, being NucleOS itself.
 */
export function PlayerCard({
  as: Element = "div",
  tier = 0,
  tone,
  provider,
  mark,
  figure,
  art,
  name,
  sub,
  corner,
  stats,
  children,
  foot,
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
    <Element className={classes} data-tier={tier} data-tone={tone} data-provider={providerKey(provider)} aria-label={ariaLabel} style={style}>
      <div className="ui-pcard-top">
        <div className="ui-pcard-rating">
          {mark === undefined ? null : <span className="ui-pcard-mark">{mark}</span>}
          {figure === undefined ? null : (
            <span className="ui-pcard-figure">
              <span className="ui-pcard-overall">{figure.value}</span>
              <span className="ui-pcard-unit">{figure.unit}</span>
            </span>
          )}
        </div>
        {corner === undefined ? null : <div className="ui-pcard-corner">{corner}</div>}
        <div className="ui-pcard-art">{art}</div>
      </div>
      <div className="ui-pcard-band">{name}</div>
      {sub === undefined ? null : <div className="ui-pcard-sub">{sub}</div>}
      <dl className="ui-pcard-stats">
        {stats.map((stat) => (
          <div key={stat.label} className="ui-pcard-stat" title={stat.title}>
            <dt>{stat.label}</dt>
            <dd>{stat.value}</dd>
          </div>
        ))}
      </dl>
      {children === undefined ? null : <div className="ui-pcard-extra">{children}</div>}
      {foot === undefined ? null : <div className="ui-pcard-foot">{foot}</div>}
    </Element>
  );
}
