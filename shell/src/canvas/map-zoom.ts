// §spec mapa-do-projeto
import { percentText } from "../lib/format";

/**
 * How far out a drawing has to stand to be seen at all.
 *
 * The map's pictures are sized by the project, not the design: 64 communities
 * is a matrix 1,350px wide, and a layered community can be wider still. At
 * their own size they overflow the column in both directions.
 *
 * Pure and separate from the component: which step fits is arithmetic on two
 * numbers, tested as such.
 */

/**
 * The steps, a list rather than a slider so `fit` always lands on a round
 * factor and two screenshots of the same drawing stay comparable.
 */
export const ZOOM_STEPS = [0.25, 0.33, 0.5, 0.67, 0.8, 1, 1.25, 1.5] as const;

/** Full size, and the value everything starts at when nothing has to shrink. */
export const NO_ZOOM = 1;

/**
 * The width to assume before anything has been measured.
 *
 * The first render happens before a layout exists, and under jsdom none ever
 * does (a zero-width box would always give the smallest step). This is the main
 * column at a 1440 desktop.
 */
export const ASSUMED_ROOM = 1040;

/**
 * The largest step at which `natural` fits inside `room`.
 *
 * Never larger than 1 (blowing a small drawing up misrepresents project size),
 * and never smaller than the smallest step (below that the drawing has to be
 * entered instead).
 *
 * **The clamp is silent**, and the floor is not a legibility guarantee:
 * `text-xs` is 12px, so the third step renders it at 6px, which is where the
 * 64-community matrix opens on a 1440 desktop. {@link unreadableAt} is the
 * check, and it answers about the step this returns.
 */
export function fitZoom(natural: number, room: number): number {
  if (natural <= 0 || room <= 0) return NO_ZOOM;
  const wanted = room / natural;
  let best: number = ZOOM_STEPS[0];
  for (const step of ZOOM_STEPS) {
    if (step <= wanted && step <= NO_ZOOM) best = step;
  }
  return wanted >= NO_ZOOM ? NO_ZOOM : best;
}

/** One step out, or one step in, stopping at the ends rather than wrapping. */
export function zoomBy(current: number, direction: 1 | -1): number {
  const at = ZOOM_STEPS.indexOf(current as (typeof ZOOM_STEPS)[number]);
  // A value the steps do not hold would otherwise get `ZOOM_STEPS[-1 + 1]`, silently 0.25.
  if (at === -1) return current;
  const next = at + direction;
  if (next < 0 || next >= ZOOM_STEPS.length) return current;
  return ZOOM_STEPS[next];
}

/** How a factor is said out loud: `80%`, never `0.8` and never `80.00000001%`. */
export function zoomLabel(zoom: number): string {
  return percentText(zoom);
}

/**
 * How wide the community matrix wants to be, before anything shrinks it.
 *
 * Estimated rather than measured (measuring means rendering the table at full
 * size first, the flash this avoids); both zoom controls cover a step off.
 *
 * **An estimate that runs short is a scrollbar at `fit`**, so every term is the
 * drawing's own:
 *
 * - `CELL`: the `w-[19px]` cell plus its share of the collapsed 1px border.
 * - `LABEL_ADVANCE`: 0.6em of the 12px monospace, rounded up, so the error
 *   costs a step of zoom rather than a scrollbar.
 * - `longestLabel` is the whole row header in characters (title, space and
 *   count), measured by the caller.
 * - `FRAME`: the table's `m-3` either side, the header's `px-1`, and a margin.
 */
const CELL = 20;
/** The advance of one character of the 12px monospace the labels are set in. */
export const LABEL_ADVANCE = 7.5;
const FRAME = 24 + 8 + 12;

export function matrixWidth(columns: number, longestLabel: number): number {
  return columns * CELL + longestLabel * LABEL_ADVANCE + FRAME;
}

/**
 * The type a drawing's smallest labels are set in: Tailwind's `text-xs`.
 *
 * The matrix sets the cell numbers, the row rail and the rotated column rail
 * in it, so one number covers everything read off that picture.
 */
export const SMALLEST_TYPE = 12;

/**
 * Rendered pixels below which a digit stops being a digit.
 *
 * A floor taken from the common bound on legible interface type, not measured.
 * The case it was written for: the 64-community matrix is 1,354px wide and the
 * stage on a 1440 desktop 883px, so {@link fitZoom} opens it at `0.5` with
 * every number at 6px. Against the steps, `0.8` and up read, `0.67` and below
 * do not.
 */
export const LEGIBLE_TYPE = 9;

/**
 * What a drawing stops saying at this zoom, in the reader's words. Empty means
 * it still says everything.
 *
 * **Deliberately not a refusal, unlike `reasonsNotToDraw`.** A layered graph
 * with too many crossings is unreadable at every size, so it is not drawn. A
 * matrix carries two readings, the shape (marks either side of the diagonal)
 * and the detail (the numbers); shrinking takes only the second, and refusing
 * the whole picture would discard the half that works. So this names what is
 * gone rather than hiding what is left: a picture nobody can read is worse than
 * a sentence saying why.
 */
export function unreadableAt(zoom: number): string[] {
  const type = SMALLEST_TYPE * zoom;
  if (type >= LEGIBLE_TYPE) return [];
  return [
    `numbers and labels set at ${Math.round(type)}px, under the ${LEGIBLE_TYPE}px this reader can still make out`,
  ];
}
