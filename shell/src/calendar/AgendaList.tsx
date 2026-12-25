// §spec calendario-local
import { useState } from "react";
import { monthMatrix } from "../lib/calendar-grid";
import { UI_LOCALE } from "../lib/locale";
import { Button, Rows } from "../ui";
import { OccurrenceRow } from "./DaySheet";
import { dateKeyOf, groupByLocalDay, type Slot } from "./slot";
import type { EventOccurrence } from "../data/calendar";

/**
 * The phone's calendar (R7.13): the occurrences as a list grouped by day, under 40rem.
 *
 * The month is a small dot grid that only jumps to a date (no drag, no chips); the week is the
 * list alone. Creating goes through the same `DaySheet` / `DraftEventForm` as on desktop —
 * `onNew` opens it on the selected day — so there is still one place where anything is drafted.
 */
export interface AgendaListProps {
  /** The days the list covers, in order; days with nothing are left out. */
  days: Date[];
  occurrences: EventOccurrence[];
  selected: Slot;
  onSelect: (slot: Slot) => void;
  /** Open the day sheet (the place a new occurrence is drafted). */
  onNew: () => void;
  /** When set, a dot grid of this month is drawn above the list. */
  miniMonth?: Date;
}

function dayLabel(day: Date): string {
  return day.toLocaleDateString(UI_LOCALE, { weekday: "long", day: "numeric", month: "long" });
}

export function AgendaList({ days, occurrences, selected, onSelect, onNew, miniMonth }: AgendaListProps) {
  const byDay = groupByLocalDay(occurrences);
  const [open, setOpen] = useState<string | null>(null);
  const visible = days.filter((day) => (byDay.get(dateKeyOf(day)) ?? []).length > 0);
  const selectedKey = dateKeyOf(selected.day);

  return (
    <div className="calendar-agenda">
      {miniMonth !== undefined && (
        <div className="calendar-mini" role="group" aria-label="Jump to a day">
          {monthMatrix(miniMonth)
            .flat()
            .map((day) => {
              const key = dateKeyOf(day);
              const has = (byDay.get(key) ?? []).length > 0;
              return (
                <button
                  key={key}
                  type="button"
                  className="calendar-mini-day"
                  data-outside={day.getMonth() !== miniMonth.getMonth() ? "" : undefined}
                  aria-pressed={key === selectedKey}
                  aria-label={dayLabel(day)}
                  onClick={() => onSelect({ day, hour: null })}
                >
                  <span>{day.getDate()}</span>
                  <span className="calendar-mini-dot" data-on={has ? "" : undefined} aria-hidden="true" />
                </button>
              );
            })}
        </div>
      )}

      <div className="calendar-agenda-bar">
        <Button onClick={onNew}>New event on {selected.day.toLocaleDateString(UI_LOCALE, { day: "numeric", month: "short" })}</Button>
      </div>

      {visible.length === 0 && <p className="calendar-agenda-empty">Nothing in this period</p>}
      {visible.map((day) => {
        const key = dateKeyOf(day);
        return (
          <section key={key} className="calendar-agenda-day" aria-label={dayLabel(day)}>
            <h3 className="calendar-agenda-heading" data-selected={key === selectedKey ? "" : undefined}>
              {dayLabel(day)}
            </h3>
            <Rows label={dayLabel(day)}>
              {(byDay.get(key) ?? []).map((occurrence) => {
                const id = `${occurrence.event_id}@${occurrence.occurrence_local}`;
                return (
                  <OccurrenceRow
                    key={id}
                    occurrence={occurrence}
                    expanded={open === id}
                    onToggle={() => setOpen(open === id ? null : id)}
                  />
                );
              })}
            </Rows>
          </section>
        );
      })}
    </div>
  );
}
