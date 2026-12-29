// What is under the pointer, and what its tooltip says: a title and lines of detail.
import { oldness, plural } from "./base";
import { countWords, type Counts } from "./counts";
import type { Mark } from "./marks";
import type { Metro, MetroHit, Station } from "./metro";
import { dur, when } from "./metroModel";
import { radius, screen } from "./motion";
import type { Engine } from "./state";

export type Tip = [string, string];

export function chainOf(e: Engine, id: string) {
  const L = e.L!;
  const set = new Set<string>();
  let m = L.by.get(id);
  /* a project brings its whole sector with it */
  if (m && m.level === "project") L.marks.forEach((k) => k.pk === m!.pk && set.add(k.id));
  if (m && m.level === "tree") L.marks.forEach((k) => k.tid && k.tid === m!.tid && set.add(k.id));
  if (m && m.level === "daemon") L.marks.forEach((k) => (k.level === "top" || k.level === "sub" || k.level === "project") && set.add(k.id));
  while (m) {
    set.add(m.id);
    m = m.parent ? L.by.get(m.parent) : undefined;
  }
  return set;
}

export function hit(e: Engine, x: number, y: number): string | null {
  const L = e.L;
  if (!L) return null;
  let best: string | null = null;
  let bd = Infinity;
  for (const m of L.marks) {
    const [mx, my] = screen(e, m);
    const d = Math.hypot(x - mx, y - my);
    const reach = m.level === "daemon" ? radius(e, m) : radius(e, m) + 6;
    const score = d / reach;
    if (d <= reach && score < bd) {
      bd = score;
      best = m.id;
    }
  }
  if (best) return best;
  const label = e.labels.find((l) => {
    const m = L.by.get(l.id);
    if (!m) return false;
    const [mx, my] = screen(e, m);
    return x >= mx + l.dx && x <= mx + l.dx + l.box.w && y >= my + l.dy && y <= my + l.dy + l.box.h;
  });
  return label ? label.id : null;
}

const words = (c: Counts) => countWords(c, true).map((w) => w[0]).join(" · ") || "quiet";

export function describe(e: Engine, m: Mark): Tip {
  const data = e.data!;
  const L = e.L!;
  const ago = (since: number | null | undefined) => (since ? oldness(Math.max(0, e.clock + (performance.now() - e.got) / 1000 - since)) : "");
  if (m.level === "daemon") {
    const n = data.idleSessions;
    return ["Daemon", [e.stale ? "not current" : "", m.testing ? "testing master" : "", words(L.total), n ? plural(n, "idle session") : ""].filter(Boolean).join(" · ")];
  }
  if (m.level === "project")
    return [m.name, words(m.counts!) + (m.counts!.waiting ? " · " + m.counts!.waiting + " waiting" : "") + (m.quiet ? " · " + m.quiet + " quiet" : "")];
  if (m.level === "idle") return [m.name, "idle"];
  if (m.kind === "fold") {
    const p = data.projects.find((x) => x.key === m.pk)!;
    const shown = new Set(L.marks.filter((k) => k.kind === "tree").map((k) => k.tid));
    const f = m.folded!;
    const counts: [number, string][] = [[f.stuck, "stuck"], [f.agents, "agents"], [f.testing, "testing"], [f.waiting, "waiting"]];
    const line = counts.filter((x) => x[0]).map((x) => x[0] + " " + x[1]).join(" · ");
    return [m.name + " trees", line + "\n" + p.trees.filter((t) => !shown.has(t.id)).map((t) => t.name).slice(0, 12).join("\n")];
  }
  if (m.level === "tree") {
    const st = m.state === "quiet" ? "waiting" : m.state === "stuck" ? "stuck" : m.state === "testing" ? "testing" : plural(m.agents!, "agent");
    return [m.name, [st, m.text && m.text.toLowerCase() !== st ? m.text : "", m.done ? m.done + " done" : "", ago(m.since)].filter(Boolean).join(" · ")];
  }
  if (m.level === "branch") return [m.name, [m.state === "quiet" ? "waiting" : m.state, m.text, ago(m.since)].filter(Boolean).join(" · ")];
  if (m.names && m.level === "top") return [m.name, "Running\n" + [...new Set(m.names)].join("\n")];
  const what: Record<string, string> = {
    session: "session", agent: "agent", master: "daemon check", test: m.level === "leaf" ? "test" : "daemon check", sub: "subagent",
  };
  return [m.name, [what[m.kind], "running", ago(m.since)].filter(Boolean).join(" · ") + (m.hint ? "\n" + m.hint : "")];
}

export function hitMetro(M: Metro | null, x: number, y: number): MetroHit | null {
  if (!M || !M.lanes.length) return null;
  for (const l of M.lanes) for (const s of l.marks) if (Math.hypot(x - s.x, y - s.y) <= 11) return { lane: l.key, mark: s, l };
  for (const l of M.lanes) if (l.pre && x >= l.xa - 20 && x <= l.xa && Math.abs(y - l.y) <= 9) return { lane: l.key, l, entry: true };
  for (const n of M.names)
    if (x >= n.x && x <= n.x + n.w && y >= n.y && y <= n.y + n.h)
      return n.lane === "fold" ? { lane: "fold", l: M.fold! } : { lane: n.lane, l: M.lanes.find((l) => l.key === n.lane)! };
  if (M.fold && x >= M.fold.xa && x <= M.x1 && Math.abs(y - M.fold.y) < 8) return { lane: "fold", l: M.fold };
  let best: MetroHit | null = null;
  let bd = 8;
  for (const l of M.lanes)
    if (x >= l.xa && x <= l.xb + 4) {
      const d = Math.abs(y - l.yAt(x));
      if (d < bd) {
        bd = d;
        best = { lane: l.key, l };
      }
    }
  return best;
}

export function describeMetro(M: Metro, h: MetroHit): Tip {
  const now = M.model.now;
  if (h.lane === "fold") {
    const { items, state } = h.l as NonNullable<Metro["fold"]>;
    const names = items.slice(0, 14).map((l) => l.name).join("\n") + (items.length > 14 ? "\n+" + (items.length - 14) : "");
    return [h.l.name + " · click to show", state + "\n" + names];
  }
  const l = h.l as Metro["lanes"][number];
  if (h.entry) return [l.name, "Started " + when(l.from!, now) + (l.earlier ? " · " + l.earlier + " earlier steps" : "")];
  const say = (s: Station) => [when(s.t, now), s.dur ? dur(s.dur) + (s.running ? " so far" : "") : "", s.running ? "Running" : s.result || ""].filter(Boolean).join(" · ");
  if (h.mark) {
    const it = h.mark.items;
    if (it.length === 1) return [it[0].kind + " · " + (it[0].what || l.name), [say(it[0]), l.hint].filter(Boolean).join("\n")];
    const rows = it.slice(-9).map((s) => [s.kind, s.what, say(s)].filter(Boolean).join(" · "));
    return [l.name, rows.join("\n") + (it.length > 9 ? "\n+" + (it.length - 9) + " earlier" : "")];
  }
  const line = [l.ended ? "" : l.state, l.t0 != null ? "started " + when(l.from ?? l.t0, now) : "not started", l.done ? "ended " + when(l.t1!, now) : ""];
  return [l.name, [line.filter(Boolean).join(" · "), l.hint].filter(Boolean).join("\n")];
}
