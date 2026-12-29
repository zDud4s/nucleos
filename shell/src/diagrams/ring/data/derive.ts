/** The trees of the picture: names, groups, periods and the stuck rule. */
import type { RingBranch, RingGroup, RingSegment, RingTree, RingVerdict } from "../types";
import { runPlace, runSince, unitKey, type Linkage } from "./linkage";
import { foldText, nameOf, noHeadings, words, type Headings } from "./names";
import type { RawHistory, RawState, RawUnit } from "./raw";
import { flatten, periods, type Layer } from "./periods";
import { ago, branchText, failed, STUCK_AT } from "./text";
import { ts } from "./time";

const DONE = ["merged", "dropped"];
const RANK = { T: 4, F: 3, B: 2, W: 1 } as const;
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

interface Work extends RingBranch {
  last: number | null;
  streak: number;
  checking: boolean;
  agent: boolean;
}

const at = (ref: [string, string | null]) => `${ref[0]}\n${ref[1] ?? ""}`;

function push<T>(map: Map<string, T[]>, key: string, value: T) {
  const list = map.get(key);
  if (list) list.push(value);
  else map.set(key, [value]);
}

const maxOf = (xs: number[]) => xs.reduce<number | null>((m, x) => (m === null || x > m ? x : m), null);
const minOf = (xs: number[]) => xs.reduce<number | null>((m, x) => (m === null || x < m ? x : m), null);

/** The first element with the greatest rank, as Python's `max` picks it. */
function best<T>(xs: T[], rank: (x: T) => number[]): T | null {
  let top: T | null = null;
  for (const x of xs) {
    if (top === null) top = x;
    else {
      const a = rank(x);
      const b = rank(top);
      const i = a.findIndex((v, k) => v !== b[k]);
      if (i >= 0 && a[i] > b[i]) top = x;
    }
  }
  return top;
}

export function derive(raw: RawState, history: RawHistory, now: number, link: Linkage, heading: Headings = noHeadings): RingTree[] {
  const journal = new Map(raw.journal.map((t) => [t.id, t]));
  const liveChecks = new Map<string, number[]>();
  const liveRuns = new Map<string, number[]>();
  const unitsOf = new Map<string, Map<RawUnit["unit"], RawUnit>>();
  const units = (key: string) => unitsOf.get(key) ?? unitsOf.set(key, new Map()).get(key)!;

  for (const u of raw.queue) {
    const ref = unitKey(u, link);
    if (!ref) continue;
    units(at(ref)).set(u.unit, u);
    const since = ts(u.started_at);
    if (u.status === "running" && since !== null) push(liveChecks, at(ref), since);
  }
  for (const [worktree, list] of Object.entries(history)) {
    const ref = link.worktreeOf.get(worktree);
    if (!ref) continue;
    const mine = units(at(ref));
    // The queue's own view of a live unit wins over a later read of it.
    for (const u of list) if (!mine.has(u.unit)) mine.set(u.unit, u);
  }
  for (const r of raw.runs) {
    if (r.status !== "running") continue;
    const ref = runPlace(r, link, now);
    if (typeof ref !== "string") push(liveRuns, at(ref), runSince(r) ?? now);
  }

  const trees: RingTree[] = [];
  for (const [tid, tree] of Object.entries(raw.trees)) {
    const journalBranches = new Map((journal.get(tid)?.branches ?? []).map((b) => [b.name, b]));
    const created = ts(tree.created_at)!;
    const partial = raw.partial?.has(tid) ?? false;
    const manifest = tree.manifest.branches;
    const branches: Work[] = [];
    for (const [n, b] of Object.entries(manifest)) {
      const j = journalBranches.get(n);
      const key = at([tid, n]);
      const segs = periods(j, unitsOf.get(key)?.values() ?? [], minOf(liveRuns.get(key) ?? []), now, partial);
      const gates: RingVerdict[] = (j?.gates ?? [])
        .map((g): RingVerdict => [ts(g.at)!, g.verdict])
        .sort((x, y) => x[0] - y[0] || (x[1] < y[1] ? -1 : x[1] > y[1] ? 1 : 0));
      let streak = 0;
      while (streak < gates.length && gates[gates.length - 1 - streak][1] === "red") streak++;
      let bad: [number, number] | null = null;
      if (streak) {
        const first = gates[gates.length - streak][0];
        const test = segs.find((s) => s[2] === "T" && s[0] < first && first <= s[1] + 300);
        bad = [test ? test[0] : first, gates[gates.length - 1][0]];
      }
      const entries = j?.journal ?? [];
      const started = entries.filter((e) => e.kind === "branch_started").map((e) => ts(e.at)!);
      const events = entries
        .filter((e) => ["branch_started", "run_opened", "run_closed", "close", "merge", "widen_paths"].includes(e.kind))
        .map((e) => ts(e.at)!);
      events.push(...gates.map((g) => g[0]), ...segs.filter((s) => s[2] !== "W").map((s) => s[1]));
      const t0 = minOf([...started, ...segs.map((s) => s[0])]) ?? ts(b.slot_reserved_at);
      const last = maxOf(events);
      const t1 = DONE.includes(b.state) ? ts(b.merged_at || b.dropped_at) || last || t0 : now;
      const base = b.base;
      branches.push({
        key: n,
        parent: n === "root" ? null : base && base !== n && Object.prototype.hasOwnProperty.call(manifest, base) ? base : "root",
        name: n === "root" ? "Main line" : words(n),
        state: b.state,
        t0,
        t1,
        last,
        segs,
        gates,
        streak,
        bad,
        checking: liveChecks.has(key),
        agent: liveRuns.has(key),
        live: maxOf([...(liveChecks.get(key) ?? []), ...(liveRuns.get(key) ?? [])]),
        group: "quiet",
        text: "",
        done: false,
      });
    }

    const working = branches.filter((x) => x.checking || x.agent);
    const rootRuns = liveRuns.get(at([tid, null])) ?? [];
    const open = branches.filter((x) => !DONE.includes(x.state) && x.state !== "queued" && x.last);
    const notParked = open.filter((x) => x.state !== "parked");
    const current = best(notParked.length ? notParked : open, (x) => [x.last!]);
    for (const x of branches) {
      x.group = working.includes(x) ? "working" : !DONE.includes(x.state) && x.streak >= STUCK_AT ? "stuck" : "quiet";
      x.text = branchText(x, now, partial);
      x.done = DONE.includes(x.state) && x.group !== "working";
    }

    let lead: Work | null = null;
    let group: RingGroup;
    let text: string;
    if (working.length || rootRuns.length) {
      group = "working";
      lead = best(working, (x) => [x.streak, x.live ?? 0]);
      text = lead ? lead.text : "Agent working";
    } else if (current && current.streak >= STUCK_AT) {
      group = "stuck";
      lead = current;
      text = failed(current.streak, partial ? null : now - current.last!);
    } else {
      group = "quiet";
      const last = maxOf(branches.filter((x) => x.last).map((x) => x.last!));
      if (tree.waiting_after?.tree) text = "Waiting for another tree";
      else if (!last) text = "Not started";
      else if (branches.every((x) => DONE.includes(x.state))) text = partial ? "Finished" : `Finished ${ago(now - last)} ago`;
      else text = partial ? "" : `Last step ${ago(now - last)} ago`;
    }

    // The tree's bar: what any of its branches was doing; the branch in the sentence on top.
    let segs: RingSegment[] =
      group === "stuck"
        ? lead!.segs
        : flatten(branches.flatMap((x) => x.segs.map((s): Layer => [(x === lead ? 10 : 0) + RANK[s[2]], s[0], s[1], s[2]])));
    let live: number | null = null;
    if (group === "working") {
      live = lead ? lead.live : maxOf(rootRuns);
      if (!lead) segs = flatten([...segs.map((s): Layer => [1, s[0], s[1], s[2]]), [2, live!, now, "B"]]);
    }
    const kids = [...branches]
      .sort((x, y) => Number(x.t0 === null) - Number(y.t0 === null) || (x.t0 ?? 0) - (y.t0 ?? 0) || (x.key < y.key ? -1 : x.key > y.key ? 1 : 0))
      .map(({ last: _last, streak: _streak, checking: _checking, agent: _agent, ...kid }): RingBranch => kid);
    trees.push({
      id: tid,
      name: nameOf(tree, tid, heading),
      t0: created,
      group,
      text,
      segs,
      live,
      gates: group === "stuck" ? lead!.gates : null,
      bad: group === "stuck" ? lead!.bad : null,
      last: Math.max(created, ...branches.filter((x) => x.last).map((x) => x.last!)),
      kids,
      ...(partial ? { partial } : {}),
    });
  }

  nameTwins(trees);
  const order: RingGroup[] = ["working", "stuck", "quiet"];
  const rank = (t: RingTree) => (t.group === "working" ? -t.t0 : -t.last);
  return trees.sort((a, b) => order.indexOf(a.group) - order.indexOf(b.group) || rank(a) - rank(b));
}

/** No two names that read the same. */
function nameTwins(trees: RingTree[]) {
  const seen = new Map<string, RingTree[]>();
  for (const t of trees) push(seen, foldText(t.name).slice(0, 60), t);
  const day = (t: RingTree) => {
    const d = new Date(t.t0 * 1000);
    return `${String(d.getDate()).padStart(2, "0")} ${MONTHS[d.getMonth()]}`;
  };
  for (const twins of seen.values()) {
    if (twins.length < 2) continue;
    [...twins]
      .sort((a, b) => a.t0 - b.t0)
      .forEach((t, i) => {
        const same = twins.filter((o) => day(o) === day(t)).length;
        t.name += ` (${day(t)}${same === 1 ? "" : `, ${i + 1}`})`;
      });
  }
}

