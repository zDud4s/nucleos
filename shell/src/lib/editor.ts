/**
 * Which of the editor's conversations are happening right now.
 *
 * Kept apart from the page, like `mention.ts`: what counts as "still going" is a decision about
 * *data*, so this module must not import a component.
 */

/**
 * How long after its last line a session still counts as one somebody is in.
 *
 * Two minutes because the gap to survive is a person reading an answer and deciding what to say
 * next, while the file stays silent. Shorter and the mark flickers off at the moment the answer
 * arrived. Deliberately not tied to the poll rate: polling decides how soon a change is noticed,
 * this decides what counts as one.
 */
export const STILL_IN_IT_MS = 2 * 60 * 1000;

/**
 * Whether this session is one somebody is in right now.
 *
 * What is known is when the CLI last wrote to the file, so that is what this measures.
 *
 * A timestamp slightly AHEAD of this clock counts as recent rather than broken: clock skew is
 * ordinary, and the last line is still the most recent thing that happened.
 *
 * An unreadable timestamp claims nothing: it is not evidence of a live session.
 */
export function stillGoing(lastActivity: string, now: number): boolean {
  const written = Date.parse(lastActivity);
  if (Number.isNaN(written)) return false;
  return written >= now - STILL_IN_IT_MS;
}
