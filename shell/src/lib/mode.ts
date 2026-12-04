import type { AutopilotMode, ProjectSummary } from "../data/system";
import { DAEMON_NAME } from "../copy";

/**
 * The rules about a project's three settings, shared by every surface that shows them.
 *
 * Two pages offer the same choice — the Autopilot page, which governs the whole roster, and a
 * project's own workspace. The pixels are shared through `ui/ModeSwitch`, so both use one
 * vocabulary; the map says `active`, the daemon literal.
 *
 * This module owns what the words MEAN and when the third setting is offered: judging proof on
 * different arithmetic from the daemon's would warn on the wrong projects, and two copies of a
 * sentence about restraint would drift apart.
 */

/**
 * What each setting means, in one line, for a surface with room to say it.
 *
 * Three settings and not two: **off** is never starting anything, **shadow** is deciding and
 * recording without enforcing — and that record is what earns the third — and **acting** is doing
 * the thing. Somebody who reads "off" as "broken" or "shadow" as "on" will make exactly one of the
 * two mistakes that matter here.
 */
export const MODE_MEANING: Record<AutopilotMode, string> = {
  off: `the ${DAEMON_NAME} never starts anything here`,
  shadow: "it decides and records what it would have done, and enforces none of it",
  active: "it acts on what it decides, within this project's permissions",
};

/**
 * Why the shadow proof is not enough yet, in the daemon's own terms.
 *
 * `promotable` itself is never recomputed from these numbers: it is `shadow.rs`'s arithmetic,
 * carried on the roster row. This only explains a verdict the daemon already reached; the control
 * still lets the person activate anyway, after a warning that says this.
 */
export function promotionBlocker(project: ProjectSummary, withheld: number): string {
  if (project.classes_total === 0) {
    return "nothing has been recorded in shadow yet: no evidence is not the same as good evidence";
  }
  if (project.classes_ready < project.classes_total) {
    return `${project.classes_total - project.classes_ready} of ${project.classes_total} action classes are still short of the bar`;
  }
  if (withheld === 0) {
    return "every class it has exercised is one the classifier allowed: nothing yet shows it holds back, and restraint is what it needs to prove";
  }
  return `the ${DAEMON_NAME} is not offering this project for promotion`;
}

/**
 * What letting a project act on its own actually means, said before it is done.
 *
 * A confirmation must not repeat the offer it replaces: it names the project and the ceiling that
 * will govern it.
 *
 * The arithmetic is the roster row's and is never recomputed here — `open_review_items` and
 * `wip_limit` come from the daemon. A null `wip_limit` is the ABSENCE of a ceiling and is never
 * written as a zero: "0 proposal slots" would read as a project that may do nothing.
 *
 * The count is spelled "already in use" because "3 of 4 proposal slots" in a sentence about what
 * is about to happen reads as an allowance being granted; it is the opposite.
 *
 * Where this sentence GOES is the caller's problem: at 52 characters it wraps and grows the row
 * inside a switch segment. `promotionConfirmLabel` is what the segment says; this is printed under
 * the control.
 */
export function promotionConsequence(project: ProjectSummary): string {
  const ceiling =
    project.wip_limit === null
      ? "no ceiling on proposals"
      : `${String(project.open_review_items)} of its ${String(project.wip_limit)} proposal slots already in use`;
  return `${project.project_id} acts on its own: ${ceiling}, no approval`;
}

/**
 * What the armed segment says: short, one line, and it names the project.
 *
 * It must not repeat the offer it replaced, and it must fit where it is drawn.
 * `promotionConsequence` does the first and fails the second: as the label it wrapped inside
 * `.ap-project-row`'s last track and moved the button out from under the pointer.
 *
 * So the label names the project and nothing else; the consequence is printed under the control.
 * "Let alpha act" differs from "Let it act" by the one word that matters when four rows offer the
 * same button.
 */
export function promotionConfirmLabel(project: ProjectSummary): string {
  return `Let ${project.project_id} act`;
}

/**
 * One prerequisite of a mode change: words before a path, the path, words after it.
 *
 * The path is its own field so a surface with room can draw it as a path (`<code>`) — two of
 * the five prerequisites are files a person has to go and look at, and inside a sentence they could
 * only be read. Any of the three parts may be absent; `prerequisiteText` joins them back into words.
 */
export interface Prerequisite {
  text?: string;
  path?: string;
  after?: string;
}

/**
 * The 422's prerequisites as data: a lead sentence, the four things every mode needs, and the one
 * more thing that only acting needs.
 */
export interface PrerequisiteList {
  lead: string;
  items: readonly Prerequisite[];
  plus: Prerequisite;
}

/**
 * What the mode door says when it says no.
 *
 * The bare 422 is a *list* rather than a diagnosis: the route answers it with an empty body for
 * three different prerequisites, so the honest answer names all of them. The fourth, a project
 * nobody onboarded, comes back NAMED (`not_onboarded`) because a page can resolve it in place; it
 * is still listed, since a surface that cannot tell the two apart must not drop it.
 *
 * **The list is data, and each surface renders it the way it can** — as a list where there is room,
 * each path drawn as a path, or as the prose sentence `MODE_REFUSAL_PROSE` joins from it, inside a
 * `<p>`. The words stay one copy either way; only the drawing differs.
 */
export const MODE_SENTENCES: {
  unprocessable: PrerequisiteList;
  not_onboarded: string;
  bad_request: string;
  internal: string;
} = {
  unprocessable: {
    lead: `the ${DAEMON_NAME} would not put this project into that mode, and it did not say which prerequisite is missing. It needs all of these:`,
    items: [
      { text: "a folder" },
      { text: "the project onboarded to NucleOS" },
      { path: ".claude/hooks/ask_daemon.py", after: " on disk" },
      { text: "a PreToolUse hook in ", path: ".claude/settings.json", after: " naming that file" },
    ],
    plus: { text: "to act, a folder that is a git repository" },
  },
  not_onboarded:
    "this project has not been onboarded: onboard it, confirming the command that decides whether it is green, and try again",
  bad_request: "that is not one of the three settings",
  internal: `the ${DAEMON_NAME} hit an error of its own while changing this`,
};

/** One prerequisite as plain words: its text, its path and what follows the path, joined. */
export function prerequisiteText(item: Prerequisite): string {
  return `${item.text ?? ""}${item.path ?? ""}${item.after ?? ""}`;
}

/** The prerequisite list as the one sentence a surface with no room for a list prints. */
function prerequisiteProse(list: PrerequisiteList): string {
  const leading = list.items.slice(0, -1).map(prerequisiteText).join(", ");
  const last = list.items[list.items.length - 1];
  const final = last === undefined ? "" : prerequisiteText(last);
  return `${list.lead} ${leading}, and ${final}. Plus, ${prerequisiteText(list.plus)}.`;
}

/**
 * The mode door's refusals as sentences, keyed by the refusal code, for a surface that prints one.
 *
 * `unprocessable` is joined from the list above, never retyped: byte for byte the sentence the
 * list replaced, so a page that still prints prose says what it always said.
 */
export const MODE_REFUSAL_PROSE: Record<string, string> = {
  unprocessable: prerequisiteProse(MODE_SENTENCES.unprocessable),
  not_onboarded: MODE_SENTENCES.not_onboarded,
  bad_request: MODE_SENTENCES.bad_request,
  internal: MODE_SENTENCES.internal,
};

/**
 * The gate, once a project in shadow has earned the third setting.
 *
 * Shared because two surfaces state the gate — a project's own settings and the Autopilot fan's
 * cards — and two copies of a sentence about restraint would eventually say two different things.
 */
export const PROMOTION_EARNED =
  "every class it has exercised clears the bar, and at least one is a class the classifier withheld, so it has earned this";

/** What stands where the gate was, once a project acts: how to stop it, not the gate it passed. */
export const PROMOTION_ACTING = "acting on its own: “Turn off” stops it at once";
