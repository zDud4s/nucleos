// §spec calendario-local
import type { EventOccurrence } from "../data/calendar";
import { clockOfInstant, clockOfStamp, localDateOfStamp, localStamp } from "../lib/calendar-grid";

/**
 * What the grid and the day sheet agree a *selection* is.
 *
 * The month and week grids are two ways of pointing at the same thing, and the
 * sheet reads whichever is on screen, so the pointer is a shape neither view
 * owns.
 *
 * **The day is the selection; the hour is an optional refinement.** A month
 * cell can only name a day, a week slot a day and an hour; the sheet renders
 * the first and prefers the second, so one component serves both views.
 */
export interface Slot {
  /** The local day, as a real date rather than a key — the sheet needs its span. */
  day: Date;
  /**
   * The hour of the clicked slot, 0–23, or `null` for a whole-day selection.
   *
   * `null` is not "midnight": it is *no hour was named*. A day picked from the
   * month opens the draft at the start of the working day, a week slot at the
   * slot.
   */
  hour: number | null;
}

/**
 * The drag, as both grids see it.
 *
 * A grid never decides what a drop MEANS: it says what was picked up and where
 * it was let go, and `drag.ts` and the page decide the rest.
 */
export interface DragHandlers {
  /** What is under the hand right now, or `null`. Read during `dragover`. */
  dragging: EventOccurrence | null;
  onDragStart: (occurrence: EventOccurrence) => void;
  onDragEnd: () => void;
  /** `hour` is `null` from a month cell, which can only name a day. */
  onDrop: (day: Date, hour: number | null) => void;
}

/**
 * A day's own `"YYYY-MM-DD"`, built from the same local getters `monthMatrix`
 * used to construct the day — never re-parsed through a `Date`, so a grid
 * cell's key can never disagree with the box that was placed into it.
 */
export function dateKeyOf(day: Date): string {
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${day.getFullYear()}-${pad(day.getMonth() + 1)}-${pad(day.getDate())}`;
}

/** Where one occurrence draws, and whether it is sitting where it was written. */
export interface OccurrencePlacement {
  /** The local day it happens on — the cell it belongs in. */
  day: Date;
  /** The instant it starts, for the week view's geometry. */
  startsAt: Date;
  /** The instant it ends. */
  endsAt: Date;
  /** `"HH:MM"`, local. */
  clock: string;
  /** Whether an exception has moved it away from its original local start. */
  moved: boolean;
}

/**
 * Where an occurrence is drawn — which is **not** what identifies it.
 *
 * The wire carries two times for two jobs: `occurrence_local` is the ORIGINAL
 * local start and is the identity `cancel`/`move` address by, while
 * `starts_at`/`ends_at` are the instants the occurrence CURRENTLY resolves to.
 * `recurrence.rs`'s `expand` decides window membership with the resolved
 * instants and reports the original local start beside them, so an occurrence
 * moved from the 4th to the 20th comes back in the 20th's window carrying
 * `"...-04T09:00:00"`; grouping by that string would draw it on the 4th.
 *
 * So the day comes from the instant. The stamp is still preferred for the
 * clock when the two agree (exact text, no zone), and the comparison is also
 * the only way to know a move happened: the payload carries no flag. `MonthGrid`
 * and `DaySheet` both mark a moved occurrence.
 */
export function placementOf(occurrence: EventOccurrence): OccurrencePlacement {
  const startsAt = new Date(occurrence.starts_at);
  const endsAt = new Date(occurrence.ends_at);
  const asWritten = localDateOfStamp(occurrence.occurrence_local);
  const moved = asWritten === null || asWritten.getTime() !== startsAt.getTime();
  return {
    day: startsAt,
    startsAt,
    endsAt,
    clock: moved ? clockOfInstant(startsAt) : clockOfStamp(occurrence.occurrence_local),
    moved,
  };
}

/**
 * Occurrences grouped by the local day they actually happen on.
 *
 * Keyed off {@link placementOf}, never off `occurrence_local` — see there for
 * why the two differ and which one a grid is asking about.
 *
 * Sorted within each day (see {@link compareOccurrences}), since the
 * daemon's order is not stable for display.
 */
export function groupByLocalDay(occurrences: EventOccurrence[]): Map<string, EventOccurrence[]> {
  const map = new Map<string, EventOccurrence[]>();
  for (const occurrence of occurrences) {
    const key = dateKeyOf(placementOf(occurrence).day);
    const list = map.get(key);
    if (list === undefined) map.set(key, [occurrence]);
    else list.push(occurrence);
  }
  for (const list of map.values()) list.sort(compareOccurrences);
  return map;
}

/**
 * Earliest first, then by title, then by series.
 *
 * The tie-breaks are not decoration: a comparator returning 0 for two
 * occurrences at 09:00 would leave their order to the daemon's, which changes
 * between polls and shuffles the chips.
 *
 * Compared on the resolved instant, not `occurrence_local`, as the grouping
 * is: a moved occurrence would otherwise land among the wrong hour's events.
 */
export function compareOccurrences(a: EventOccurrence, b: EventOccurrence): number {
  const left = Date.parse(a.starts_at);
  const right = Date.parse(b.starts_at);
  if (left !== right) return left - right;
  if (a.title !== b.title) return a.title < b.title ? -1 : 1;
  return a.event_id - b.event_id;
}

/**
 * The local stamp a draft opened from this slot should start at.
 *
 * A day and an hour become a wall-clock string with no offset, which is what
 * the daemon stores. A slot with no hour falls back to the hour given: the
 * start of the working day, read from the config rather than assumed here.
 */
export function slotStamp(slot: Slot, fallbackHour: number): string {
  return localStamp(slot.day, slot.hour ?? fallbackHour);
}
