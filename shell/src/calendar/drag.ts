// §spec calendario-local
import type { EventOccurrence } from "../data/calendar";
import { localStamp, occurrenceMinutes } from "../lib/calendar-grid";
import { placementOf } from "./slot";

/**
 * Where a dragged occurrence lands, as arithmetic with no DOM in it.
 *
 * The hard part of dragging is deciding what "here" means on a day that might
 * be 23 hours long, which is a table test. The two grids differ only in how
 * much they can say about the drop (a month cell names a day, a week slot a
 * day and an hour), and both funnel into the one function below.
 *
 * **A translation, not a snap.** Dropping a 10:15 meeting on the 14:00 band
 * makes it 14:15, not 14:00: rounding to the hour would silently turn a
 * one-hour drag into a forty-five minute move. The `datetime-local` in
 * `DaySheet` is still the way to say an exact time, and the only way without
 * a mouse.
 */

/** What a drop asks the daemon to do, or `null` when it asks for nothing. */
export interface Move {
  /** The NEW local datetime, `"YYYY-MM-DDTHH:MM:SS"`. */
  toLocal: string;
  /** Unchanged: a move moves, and does not resize. */
  durationMinutes: number;
}

/**
 * The move a drop means, or `null` when the drop changes nothing.
 *
 * `hour` is `null` for a month cell, which can only name a day — the
 * occurrence keeps the time it already had and only its date changes.
 *
 * **The identity is not here on purpose.** A caller sends
 * `occurrence.occurrence_local` alongside this, never `toLocal`: the original
 * local start is what an exception row is keyed by, and addressing the second
 * move by where the occurrence now sits forges a duplicate.
 */
export function moveFromDrop(
  occurrence: EventOccurrence,
  day: Date,
  hour: number | null,
): Move | null {
  const at = placementOf(occurrence).startsAt;
  const toLocal = localStamp(day, hour ?? at.getHours(), at.getMinutes());

  /*
    A drop that changes nothing sends nothing: picking a block up and putting
    it back would otherwise write a real exception row saying "this occurrence
    is exactly where the series already puts it".
  */
  if (toLocal === localStamp(at, at.getHours(), at.getMinutes())) return null;

  return {
    toLocal,
    durationMinutes: occurrenceMinutes(occurrence.starts_at, occurrence.ends_at),
  };
}
