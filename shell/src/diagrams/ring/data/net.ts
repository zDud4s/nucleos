/** The network: project, trees, branches, and where a tree came from or what it waits for. */
import type { RingLink, RingLinkKind, RingNode, RingTree } from "../types";
import { noHeadings, plain, words, type Headings } from "./names";
import type { RawTree } from "./raw";

export interface Network {
  nodes: RingNode[];
  links: RingLink[];
  /** `"tree\nbranch"` to the id of its node. */
  branchIds: Map<string, string>;
}

const escape = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
/** `word` standing on its own, not inside a longer id. */
const mentions = (text: string, word: string) =>
  new RegExp(`(?<![\\p{L}\\p{N}_-])${escape(word)}(?![\\p{L}\\p{N}_-])`, "u").test(text);
const byText = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);

export function network(trees: RingTree[], raw: Record<string, RawTree>, now: number): Network {
  const nodes: RingNode[] = [{ id: "p", kind: "project", name: "NucleOS", last: now }];
  const links: RingLink[] = [];
  const branchIds = new Map<string, string>();
  const link = (a: string, b: string, kind: RingLinkKind) => links.push({ a, b, kind });

  for (const t of trees) {
    const root = `t:${t.id}`;
    nodes.push({ id: root, kind: "tree", name: plain(t.name), group: t.group, text: plain(t.text), last: t.last });
    link("p", root, "tree");
    const kids = new Map(t.kids.map((k) => [k.key, k]));
    const manifest = raw[t.id].manifest.branches;
    const made = new Map<string, string>();
    for (const [n, b] of Object.entries(manifest)) {
      const k = kids.get(n)!;
      if (b.state === "dropped" && k.group === "quiet") continue;
      const times = [k.t0, k.done ? k.t1 : null, ...k.segs.filter((s) => s[2] !== "W").map((s) => s[1]), ...k.gates.map((g) => g[0])];
      const seen = times.filter((x): x is number => Boolean(x));
      const id = `b:${t.id}/${n}`;
      nodes.push({
        id,
        kind: "branch",
        tree: root,
        name: plain(k.name),
        group: k.group,
        text: plain(k.text),
        merged: b.state === "merged",
        last: k.live ? now : seen.length ? Math.max(...seen) : t.t0,
      });
      made.set(n, id);
      branchIds.set(`${t.id}\n${n}`, id);
    }
    for (const [n, id] of made) {
      const base = manifest[n].base;
      const under = base && base !== n ? made.get(base) : undefined;
      link(base !== n && under ? under : root, id, under ? "base" : "branch");
    }
  }

  return { nodes, links, branchIds };
}

/** Appends the tickets and specs a tree came from, and what it fixes or waits for. */
export function provenance(
  { nodes, links }: Network,
  trees: RingTree[],
  raw: Record<string, RawTree>,
  heading: Headings = noHeadings,
) {
  const link = (a: string, b: string, kind: RingLinkKind) => links.push({ a, b, kind });
  const group = new Map(trees.map((t) => [t.id, t.group]));
  const lastOf = new Map(trees.map((t) => [t.id, t.last]));
  const specs = new Map<string, string[]>();
  const tickets = new Map<string, string>();
  for (const [tid, tree] of Object.entries(raw)) {
    const goal = tree.goal ?? "";
    const ticket = /^Fix ticket #?(\d+)/.exec(goal);
    if (ticket) tickets.set(ticket[1], tid);
    const spec = /\d{4}-\d{2}-\d{2}-[a-z0-9-]+?-(?:design|port)(?![\p{L}\p{N}_-])/u.exec(goal);
    if (spec) specs.set(spec[0], [...(specs.get(spec[0]) ?? []), tid]);
  }
  const byBranch = new Map(
    Object.entries(raw)
      .filter(([, v]) => v.feature_branch)
      .map(([k, v]) => [v.feature_branch!, k]),
  );
  const fixes = new Map<string, [string, string]>();
  const fix = (a: string, b: string) => fixes.set(`${a}\n${b}`, [a, b]);
  for (const [num, tid] of tickets) {
    const goal = raw[tid].goal!;
    for (const other of Object.keys(raw)) if (other !== tid && mentions(goal, other)) fix(tid, other);
    for (const [branch, other] of byBranch) if (other !== tid && mentions(goal, branch)) fix(tid, other);
    for (const m of goal.split("\n")[0].matchAll(/[Tt]icket #(\d+)/g)) {
      const target = tickets.get(m[1]);
      if (m[1] !== num && target) fix(tid, target);
    }
  }
  for (const [a, b] of [...fixes.values()].sort((x, y) => byText(x[0], y[0]) || byText(x[1], y[1]))) link(`t:${a}`, `t:${b}`, "fixes");

  for (const [name, ids] of [...specs].sort((a, b) => byText(a[0], b[0]))) {
    if (ids.length < 2 && ids.every((x) => group.get(x) === "quiet")) continue;
    const title = plain((heading(`${name}.md`) || words(name)).replace(/\s*\([^\n]*$/, ""));
    const id = `s:${name}`;
    nodes.push({ id, kind: "source", name: `Spec: ${title}`, last: Math.max(...ids.map((x) => lastOf.get(x)!)) });
    for (const x of ids) link(id, `t:${x}`, "spec");
  }
  for (const [num, tid] of [...tickets].sort((a, b) => byText(a[0], b[0]))) {
    if (group.get(tid) === "quiet") continue;
    const id = `k:${num}`;
    nodes.push({ id, kind: "source", name: `Ticket ${num}`, last: lastOf.get(tid)! });
    link(id, `t:${tid}`, "ticket");
  }
  for (const [tid, tree] of Object.entries(raw)) {
    const waits = tree.waiting_after?.tree;
    if (waits && waits in raw) link(`t:${tid}`, `t:${waits}`, "waits");
  }
}

