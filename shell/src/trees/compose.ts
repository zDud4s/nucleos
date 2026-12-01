import type { Briefing, JournalEntry, TreeWaiting } from "./types";

/**
 * UI strings composed from the daemon's structured data (spec 2026-11-28 (g)). Sentences an agent
 * or the owner wrote are never touched here; only the words around them are ours.
 */

/** A count with its noun: `plural(2, "tree")` is "2 trees". */
export function plural(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? "" : "s"}`;
}

/** Whole seconds as a short span: "under a minute", "12 min", "3 h", "2 d". */
export function waitText(secs: number): string {
  if (secs < 60) return "under a minute";
  const min = Math.floor(secs / 60);
  if (min < 60) return `${min} min`;
  const hours = Math.floor(min / 60);
  if (hours < 48) return `${hours} h`;
  return `${Math.floor(hours / 24)} d`;
}

/** "Waiting on you for 17 h". */
export function waitingLine(w: Pick<TreeWaiting, "wait_secs">): string {
  return `Waiting on you for ${waitText(w.wait_secs)}`;
}

/** "$0.99", with a "+" when some runs carry no price. */
export function costText(cost: { usd: number; unmeasured_runs: number }): string {
  return `$${cost.usd.toFixed(2)}${cost.unmeasured_runs > 0 ? "+" : ""}`;
}

/** "3/4 green" for a branch's gates, or null when none ran. */
export function gatesText(gates: { total: number; green: number }): string | null {
  return gates.total === 0 ? null : `${gates.green}/${gates.total} green`;
}

/** Local "HH:MM" of an RFC 3339 instant; the input itself when it does not parse. */
export function clock(at: string): string {
  const date = new Date(at);
  if (Number.isNaN(date.getTime())) return at;
  return date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

/** Local date and time of an RFC 3339 instant. */
export function stamp(at: string): string {
  const date = new Date(at);
  if (Number.isNaN(date.getTime())) return at;
  return date.toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}

/** The label of a journal kind: "branch_started" becomes "Branch started". */
export function kindLabel(kind: string): string {
  const spaced = kind.replace(/_/g, " ");
  return spaced.charAt(0).toUpperCase() + spaced.slice(1);
}

/** One timeline row: time, kind and the text as written. */
export function timelineRow(entry: JournalEntry): { key: number; when: string; kind: string; text: string } {
  return { key: entry.id, when: clock(entry.at), kind: kindLabel(entry.kind), text: entry.text };
}

export type BriefingKind = "ok" | "wait" | "bad" | "info";

/** The briefing as short lines. Empty sections are left out; the spend line is always there. */
export function briefingLines(b: Briefing): { kind: BriefingKind; text: string }[] {
  const lines: { kind: BriefingKind; text: string }[] = [];
  if (b.merge_ready.length > 0) {
    lines.push({ kind: "ok", text: `${plural(b.merge_ready.length, "tree")} ready to merge: ${b.merge_ready.map((t) => t.title).join(", ")}` });
  }
  const done = b.finished.filter((f) => !b.merge_ready.some((m) => m.tree_id === f.tree_id));
  if (done.length > 0) {
    lines.push({ kind: "ok", text: `${plural(done.length, "tree")} finished: ${done.map((t) => t.title).join(", ")}` });
  }
  for (const w of b.waiting) {
    lines.push({ kind: "wait", text: `${w.title} is waiting on you for ${waitText(w.wait_secs)}` });
  }
  for (const f of b.failed) {
    lines.push({ kind: "bad", text: `${f.title} ${f.status}` });
  }
  if (b.brakes.total > 0) {
    const parts: [number, string][] = [
      [b.brakes.breaker, "breaker"],
      [b.brakes.plan_limit, "plan limit"],
      [b.brakes.hourly_cap, "hourly cap"],
      [b.brakes.daily_cap, "daily cap"],
      [b.brakes.other, "other"],
    ];
    const text = parts.filter(([n]) => n > 0).map(([n, name]) => `${name} ${n}×`).join(", ");
    lines.push({ kind: "bad", text: `Brakes: ${text}` });
  }
  const origins = b.spend.by_origin.map((o) => `${o.origin} ${o.runs}`).join(", ");
  lines.push({
    kind: "info",
    text: `Spent ${costText(b.spend)} · ${plural(b.spend.runs, "run")}${origins ? ` (${origins})` : ""}`,
  });
  return lines;
}

/** Where the briefing window starts, for its heading. */
export function sinceText(b: Briefing): string {
  return b.window.defaulted ? "Last 24 hours" : `Since ${stamp(b.window.from)}`;
}
