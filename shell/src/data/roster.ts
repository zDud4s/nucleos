import type { ProjectForgets, ProjectHolds } from "./projects";
import type { ProjectSummary } from "./system";

/**
 * What the roster page decides before it can draw a row, kept pure so a test can reach it without
 * a browser: an ordering (which projects need somebody) and a set of readings.
 */

/**
 * What a project's folder is, in the three states the daemon can distinguish.
 *
 * **Never two.** `missing` is a folder that was named and is not there (broken). `unset` is a
 * project nobody has pointed anywhere (unfinished; the fix is on the Autopilot page). Collapsing
 * them sends a person hunting a moved folder into a settings screen, and vice versa.
 */
export type Folder = "ok" | "missing" | "unset";

export function folderOf(project: ProjectSummary): Folder {
  if (project.root_exists === true) return "ok";
  if (project.root_exists === false) return "missing";
  return "unset";
}

/**
 * What the last gate said, reduced to the four things it can mean.
 *
 * `none` is not a fourth kind of failure: a project with no gate command has no definition of
 * green, and saying "passed" would invent a check that never ran.
 */
export type Gate = "passed" | "failed" | "errored" | "none";

export function gateOf(project: ProjectSummary): Gate {
  switch (project.last_gate) {
    case "passed":
      return "passed";
    case "failed":
      return "failed";
    case "errored":
      return "errored";
    default:
      return "none";
  }
}

/**
 * How far up the page a project belongs.
 *
 * **The order IS the page's answer**, so it is fixed rather than left to a clicked column: the
 * sidebar already answers "where is X" alphabetically; what no other surface answers is which
 * project is broken.
 *
 * Five ranks, in the order somebody can act on them:
 *
 * 0. **The folder is a problem** — missing or never named. Nothing this project does can run, so
 *    every other reading about it is stale by definition.
 * 1. **The gate said no.** The code is broken; that is the one verdict that means it.
 * 2. **Something is waiting on a person.** Work that has stopped, and only a human restarts it.
 * 3. Everything else.
 * 4. **It is switched off**, which is nobody asking it for anything.
 *
 * **The last rank is checked first, and that is the point.** Ranks 0-2 say *this needs somebody
 * now*, and none can be true of a project the owner turned off: a missing folder on a switched-off
 * project is what switched off looks like, not a fault. The row still carries every reading.
 */
export function rankOf(project: ProjectSummary): number {
  if (project.mode === "off") return 4;
  if (folderOf(project) !== "ok") return 0;
  if (gateOf(project) === "failed") return 1;
  if (project.open_review_items > 0) return 2;
  return 3;
}

/**
 * The roster in the order the page draws it.
 *
 * Rank first, then the amount waiting descending, then the name, so the order is total and a
 * re-render never reshuffles equal rows.
 *
 * Copies rather than sorting in place: the array belongs to react-query's cache, and sorting it
 * would mutate what every other reader of that query sees.
 */
export function inAttentionOrder(rows: ProjectSummary[]): ProjectSummary[] {
  return [...rows].sort((a, b) => {
    const rank = rankOf(a) - rankOf(b);
    if (rank !== 0) return rank;
    const waiting = b.open_review_items - a.open_review_items;
    if (waiting !== 0) return waiting;
    return a.project_id.localeCompare(b.project_id);
  });
}

/**
 * The line under the title: how many, and what is wrong with them.
 *
 * **It counts what the rows count**, from the same folder probe the rows use, so the line can never
 * say "all with a folder" above rows saying `folder gone`.
 *
 * Only non-zero facts are mentioned: "25 projects · 0 broken" makes somebody read a number to learn
 * nothing.
 *
 * **Do not filter the folder counts to live projects.** `rankOf` ranks switched-off projects last,
 * but this line tallies what is out there, not who needs somebody first; filtering would stop it
 * counting what the rows count.
 */
export function headline(rows: ProjectSummary[]): string {
  if (rows.length === 0) return "no project is registered";

  const parts = [`${rows.length} ${rows.length === 1 ? "project" : "projects"}`];
  const active = rows.filter((row) => row.mode === "active").length;
  const missing = rows.filter((row) => folderOf(row) === "missing").length;
  const unset = rows.filter((row) => folderOf(row) === "unset").length;
  const failing = rows.filter((row) => gateOf(row) === "failed").length;
  const waiting = rows.reduce((total, row) => total + row.open_review_items, 0);

  if (active > 0) parts.push(`${active} acting`);
  if (missing > 0) parts.push(`${missing} with the folder gone`);
  if (unset > 0) parts.push(`${unset} with no folder named`);
  if (failing > 0) parts.push(`${failing} failing the gate`);
  // The number is `open_review_items`: pending proposals only (unreviewed shadow decisions are
  // not counted), and the word stays "item" to match the field's name.
  if (waiting > 0) parts.push(`${waiting} item${waiting === 1 ? "" : "s"} to review`);

  return parts.join(" · ");
}

/* ------------------------------------------------------------------ the exit -- */

/**
 * What a project has on record, as a phrase.
 *
 * **The checkbox is the reason this exists.** "Forget the history too" over no number asks someone
 * to lose an amount they cannot see, so the counts are read out beside it.
 *
 * Only non-zero facts, as in {@link headline}. `null` when there is genuinely nothing: a project
 * with no record has nothing to forget, and the checkbox should not be offered at all.
 */
const RECORD_NOUNS: [keyof ProjectForgets, string, string][] = [
  ["runs", "run", "runs"],
  ["jobs", "job", "jobs"],
  ["proposals", "proposal", "proposals"],
  ["decisions", "decision", "decisions"],
  ["stamps", "stamp", "stamps"],
  ["commands", "command", "commands"],
  ["feed", "feed entry", "feed entries"],
];

export function onRecord(forgets: ProjectForgets): string | null {
  const parts = RECORD_NOUNS.filter(([field]) => forgets[field] > 0).map(
    ([field, one, many]) => `${forgets[field]} ${forgets[field] === 1 ? one : many}`,
  );
  return words(parts);
}

/**
 * What is still going on here, as a phrase — or `null` when the answer is nothing.
 *
 * **Read before the button is pressed.** The daemon refuses a removal while work is in flight and
 * words it in the past tense (*nothing was removed*); this is the earlier moment, explaining why
 * the button is off without making somebody press it.
 */
export function heldBy(holds: ProjectHolds): string | null {
  const parts: string[] = [];
  if (holds.slots > 0) parts.push(`${holds.slots} ${holds.slots === 1 ? "slot" : "slots"} in flight`);
  if (holds.worktrees > 0) {
    parts.push(`${holds.worktrees} ${holds.worktrees === 1 ? "worktree" : "worktrees"} checked out`);
  }
  return words(parts);
}

/** `a`, `a and b`, `a, b and c` — the last join is a word, because a list read aloud has one. */
function words(parts: string[]): string | null {
  if (parts.length === 0) return null;
  if (parts.length === 1) return parts[0];
  return `${parts.slice(0, -1).join(", ")} and ${parts[parts.length - 1]}`;
}
