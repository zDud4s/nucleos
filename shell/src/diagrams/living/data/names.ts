/** Short truthful names for runs and trees. A prompt's own words are never used as a name. */
import { ts } from "../../ring/data/time";
import type { LivingRunRow, RunFacts } from "./raw";

/** How the prompt of a run that resumes a paused one opens. */
export const PAUSED = "This run paused when it";

/** An ISO time of the daemon as epoch seconds; one without a zone is UTC. */
export function stamp(s: string | null | undefined): number | null {
  if (!s) return null;
  return ts(/(Z|[+-]\d{2}:?\d{2})$/i.test(s) || !/\d{2}:\d{2}/.test(s) ? s : `${s}Z`);
}

export function oneLine(s: unknown, n = 90): string {
  return String(s ?? "").trim().split("\n")[0].slice(0, n);
}

/** What a run is, read off the fixed openings the daemon writes; null for any other prompt. */
export function kindOf(prompt: string | null | undefined): string | null {
  const p = prompt ?? "";
  if (p.startsWith("NucleOS role instructions")) {
    const role = /\bRole: ([A-Za-z][A-Za-z _-]{1,30})/.exec(p)?.[1].trim();
    return role ? role.slice(0, 1).toUpperCase() + role.slice(1).toLowerCase() : null;
  }
  if (p.startsWith("You are resolving a merge conflict")) return "Merge conflict fix";
  const ticket = /^Verification ticket (\d+) finished/.exec(p);
  if (ticket) return `Verify follow-up #${ticket[1]}`;
  if (p.startsWith("Classify this open decision")) return "Decision classifier";
  if (p.startsWith("You are a headless node")) return "Tree node";
  return null;
}

const two = (n: number) => String(n).padStart(2, "0");

/** Chat title, else the tree node it works for, else the kind of run, else its start time. */
export function agentName(run: LivingRunRow, facts: RunFacts | undefined): string {
  if (run.chat_title) return oneLine(run.chat_title);
  const part = facts?.partOf;
  const node = oneLine(part?.node_title || part?.title, 60);
  if (node) return node;
  const prompt = run.prompt_excerpt;
  const resumed = Boolean(facts?.resumed) || (prompt ?? "").startsWith(PAUSED);
  let name = kindOf(resumed ? facts?.first : prompt);
  if (!name) {
    const since = stamp(run.created_at);
    const at = since ? new Date(since * 1000) : null;
    name = at ? `Agent ${two(at.getHours())}:${two(at.getMinutes())}` : "Agent";
  }
  return resumed ? `${name} (resumed)` : name;
}

/** A tree's title without its own id in front and without local paths. */
export function shortTitle(tree: { id: string; title?: string | null }): string {
  let s = oneLine(tree.title, 400);
  if (s.startsWith(`${tree.id} - `)) s = s.slice(tree.id.length + 3);
  s = s.replace(/\s*(of the spec\s+)?[A-Za-z]:\\\S*/g, "").trim();
  return s.slice(0, 90) || tree.id.slice(0, 40);
}
