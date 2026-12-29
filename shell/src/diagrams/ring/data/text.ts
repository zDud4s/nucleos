/** The sentences said about a branch. */

export const STUCK_AT = 3;

export function ago(s: number): string {
  if (s < 3600) return `${Math.trunc(Math.max(1, Math.floor(s / 60)))}m`;
  if (s < 48 * 3600) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

/** `quietFor` is null when the records are not all in: how long ago is then left unsaid. */
export function failed(n: number, quietFor: number | null): string {
  if (quietFor === null) return `Failed ${n} times`;
  if (quietFor < 600) return `Failed ${n} times, just now`;
  return `Failed ${n} times, stopped ${ago(quietFor)} ago`;
}

export function nth(n: number): string {
  const suffix = n % 100 >= 10 && n % 100 <= 20 ? "th" : (["th", "st", "nd", "rd"][n % 10] ?? "th");
  return `${n}${suffix}`;
}

export interface BranchFacts {
  state: string;
  streak: number;
  checking: boolean;
  agent: boolean;
  t1: number | null;
  last: number | null;
}

export function branchText(x: BranchFacts, now: number, partial = false): string {
  const n = x.streak;
  if (x.checking || x.agent) {
    const word = x.checking ? "Testing" : n ? "Fixing" : "Building";
    return n ? `${word}, ${nth(n + 1)} try` : word;
  }
  if (x.state === "merged") return x.t1 ? `Merged ${ago(now - x.t1)} ago` : "Merged";
  if (x.state === "dropped") return x.t1 ? `Dropped ${ago(now - x.t1)} ago` : "Dropped";
  if (!x.last) return "Not started";
  if (n >= STUCK_AT) return failed(n, partial ? null : now - x.last);
  if (x.state === "parked") return partial ? "Paused" : `Paused ${ago(now - x.last)} ago`;
  if (partial) return "";
  return `Last step ${ago(now - x.last)} ago`;
}
