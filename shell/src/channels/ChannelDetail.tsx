import type { ReactNode } from "react";
import "../pages/settings.css";
import "../settings/rows.css";
import "./detail.css";

/**
 * The frame of a messaging channel's detail (System > Channels): the same header a settings document
 * has (name, about mark, state and age on the left, actions on the right), then one column of groups.
 */
export function ChannelDetail({
  title,
  state,
  meta,
  about,
  actions,
  children,
}: {
  title: string;
  /** The state badge(s). */
  state?: ReactNode;
  /** A quiet reading after the state, e.g. a relative time. */
  meta?: ReactNode;
  /** The about mark (a `Tip`). */
  about?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="st-document">
      <div className="set-doc-head chd-head">
        <div className="set-doc-name">
          <h2>{title}</h2>
          {about}
          {state}
          {meta === undefined || meta === null ? null : <span className="set-doc-state">{meta}</span>}
        </div>
        <div className="set-doc-actions">{actions}</div>
      </div>
      {children}
    </section>
  );
}

/** One titled group of the detail: a small heading over one card of rows. */
export function ChannelGroup({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="set-group">
      <div className="set-group-title">
        <h3>{title}</h3>
      </div>
      <div className="st-card">{children}</div>
    </section>
  );
}
