import type { ReactNode } from "react";
import { Button } from "./Button";
import { Row } from "./Rows";
import { Tip } from "./Tip";
import "./settings.css";

export interface SettingsSectionProps {
  title: string;
  tip?: ReactNode;
  /** The section's one action, at the end of the heading. */
  aside?: ReactNode;
  /** One faint line under the title: a count, a window, a total. */
  meta?: ReactNode;
  /** Names the section as a region, for a reader who jumps between them. */
  label?: string;
  children: ReactNode;
}

/**
 * One titled group of settings: the heading on the page ground, its rows in one card.
 *
 * The children are a `Rows` or a `SettingsCard` (which draw the card), or a waiting/empty state in
 * its place.
 */
export function SettingsSection({ title, tip, aside, meta, label, children }: SettingsSectionProps) {
  return (
    <section className="st-section" aria-label={label}>
      <div className="st-section-head">
        <div className="st-section-name">
          <h2 className="st-section-title">{title}</h2>
          {tip}
        </div>
        {meta !== undefined && <p className="st-section-meta">{meta}</p>}
        {aside !== undefined && <div className="st-section-aside">{aside}</div>}
      </div>
      <div className="st-section-body">{children}</div>
    </section>
  );
}

/** One card for parts of different kinds (facts, rows, a table), with a hairline between them. */
export function SettingsCard({ children }: { children: ReactNode }) {
  return <div className="st-card">{children}</div>;
}

export interface SettingsRowProps {
  label: ReactNode;
  /** The id of the control the label names; omit when the control names itself. */
  htmlFor?: string;
  tip?: ReactNode;
  /** A result or an error that belongs to this row, full width under the line. */
  note?: ReactNode;
  /** The label takes the first line and the control the full width of a second. */
  stacked?: boolean;
  /** A modifier on the control column (its width). */
  controlClassName?: string;
  dense?: boolean;
  children: ReactNode;
}

/** One row of a settings card: what it is on the left, its value or control on the right. */
export function SettingsRow({ label, htmlFor, tip, note, stacked = false, controlClassName, dense, children }: SettingsRowProps) {
  return (
    <Row dense={dense}>
      <div className={stacked ? "sy-prefrow sy-prefrow-stacked" : "sy-prefrow"}>
        <span className="sy-prefrow-label">
          {htmlFor === undefined ? <span>{label}</span> : <label htmlFor={htmlFor}>{label}</label>}
          {tip}
        </span>
        <div className={controlClassName === undefined ? "sy-prefrow-control" : `sy-prefrow-control ${controlClassName}`}>{children}</div>
      </div>
      {note}
    </Row>
  );
}

export interface SaveActionsProps {
  dirty: boolean;
  saving?: boolean;
  /** Something else is in flight, so nothing can be sent yet. */
  blocked?: boolean;
  onSave?: () => void;
  onDiscard: () => void;
  /** The button's words, when the page has more than one thing to save. */
  label?: string;
  /** Replaces the Save button, for a save that has to be confirmed. */
  action?: ReactNode;
  /** Draw them as the last line of a `SettingsCard`. */
  foot?: boolean;
}

/** What an edited form offers: its state, the way back and the way forward. A clean form draws nothing. */
export function SaveActions({ dirty, saving = false, blocked = false, onSave, onDiscard, label = "Save", action, foot = false }: SaveActionsProps) {
  if (!dirty && !saving) return null;
  const parts = (
    <>
      <span className="st-unsaved">{saving ? null : "Unsaved changes"}</span>
      <Button variant="quiet" disabled={saving} onClick={onDiscard}>
        Discard
      </Button>
      {action ?? (
        <Button variant="primary" disabled={saving || blocked} onClick={onSave}>
          {saving ? "Saving…" : label}
        </Button>
      )}
    </>
  );
  return foot ? <div className="st-foot">{parts}</div> : parts;
}

export interface Fact {
  label: string;
  value: ReactNode;
  /** A second line under the value. */
  detail?: ReactNode;
  tone?: "warn" | "danger";
  tip?: ReactNode;
}

/** Read-only figures in one line: a small label over its value, wrapping when narrow. */
export function Facts({ items, label }: { items: readonly Fact[]; label?: string }) {
  return (
    <dl className="st-facts" aria-label={label}>
      {items.map((item) => (
        <div key={item.label} className="st-fact">
          <dt>
            {item.label}
            {item.tip === undefined ? null : <Tip name={`About ${item.label.toLowerCase()}`} persist tip={item.tip} />}
          </dt>
          <dd className={item.tone === undefined ? undefined : `st-fact-${item.tone}`}>{item.value}</dd>
          {item.detail !== undefined && <dd className="st-fact-detail">{item.detail}</dd>}
        </div>
      ))}
    </dl>
  );
}
