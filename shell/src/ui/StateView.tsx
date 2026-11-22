import type { ReactNode } from "react";

export type StateViewKind = "empty" | "error" | "success";

export interface StateViewProps {
  kind: StateViewKind;
  /** The one line: what is (not) there. */
  title: string;
  /** Optional second line, quiet. Keep it to a clause: the cause of an error, say. */
  detail?: string;
  /** The one gesture that moves on: a Button or a link. */
  action?: ReactNode;
  /** `block` fills a card or a page; `inline` is a compact line for a small panel. */
  size?: "block" | "inline";
}

const GLYPH: Record<StateViewKind, ReactNode> = {
  empty: (
    <>
      <rect x="8" y="12" width="38" height="30" rx="6" />
      <path d="M8 24h12l3 5h8l3-5h12" />
    </>
  ),
  error: (
    <>
      <path d="M27 7L50 47H4z" />
      <path d="M27 21v13M27 40h.01" />
    </>
  ),
  success: (
    <>
      <circle cx="27" cy="27" r="20" />
      <path d="M17 27.5l7 7 13-14" />
    </>
  ),
};

/**
 * M4: the three end states of a read or an action. Empty, error and success, one pattern.
 *
 * The glyph pops in with the T3 spring; an error also shakes once. Errors are `role="alert"`,
 * the others `role="status"`. When the shape of the content is known and the wait is short, use
 * a Skeleton instead; this is for a read that has finished.
 */
export function StateView({ kind, title, detail, action, size = "block" }: StateViewProps) {
  return (
    <div
      className={`ui-stateview ui-stateview-${kind} ui-stateview-${size}`}
      role={kind === "error" ? "alert" : "status"}
    >
      <svg className="ui-stateview-glyph" viewBox="0 0 54 54" fill="none" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        {GLYPH[kind]}
      </svg>
      <b className="ui-stateview-title">{title}</b>
      {detail !== undefined && <span className="ui-stateview-detail">{detail}</span>}
      {action !== undefined && <span className="ui-stateview-action">{action}</span>}
    </div>
  );
}
