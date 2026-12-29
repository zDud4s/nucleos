// What the page says around the canvas, as plain data: crumbs, counts, the time window, freshness.
import type { LivingRoute } from "../types";
import { oldness } from "./base";
import { countsOf, countWords, type Word, type WordClass } from "./counts";
import type { Engine } from "./state";

export interface Crumb {
  text: string;
  to: LivingRoute;
  cls: "home" | "mid" | "";
  current: boolean;
}

export interface Chrome {
  crumbs: Crumb[];
  words: Word[];
  metro: boolean;
  range: { items: { text: string; to: LivingRoute; current: boolean }[]; older: number } | null;
  asof: { text: string; live: boolean; title: string };
  stale: boolean;
}

export const emptyChrome: Chrome = {
  crumbs: [{ text: "NucleOS", to: {}, cls: "home", current: true }], words: [], metro: false, range: null,
  asof: { text: "connecting", live: false, title: "" }, stale: false,
};

/** The route with nothing absent left in it, and nothing below a missing level. */
export function normalRoute(a: LivingRoute): LivingRoute {
  const out: LivingRoute = {};
  if (!a.project) return out;
  out.project = a.project;
  if (a.tree) out.tree = a.tree;
  if (a.tree && a.branch) out.branch = a.branch;
  if (a.range) out.range = a.range;
  if (a.page) out.page = a.page;
  return out;
}
export const sameRoute = (a: LivingRoute, b: LivingRoute) => JSON.stringify(normalRoute(a)) === JSON.stringify(normalRoute(b));
export const up = (a: LivingRoute): LivingRoute =>
  normalRoute(a.branch ? { project: a.project, tree: a.tree, range: a.range } : a.tree ? { project: a.project, range: a.range } : {});

/** How old the picture is; also says whether it is to be shown frozen. */
export function freshness(e: Engine) {
  const age = e.age === null ? null : e.age + (performance.now() - e.got) / 1000;
  const label = e.isDown ? "NucleOS not running" : age !== null && age > 14 ? "data " + oldness(age) + " old" : age === null ? "connecting" : "live";
  e.stale = label !== "live" && label !== "connecting";
  if (e.stale) e.pulses = [];
  const title = Object.entries(e.sources)
    .map(([k, v]) => (v.error ? k + ": " + v.error : ""))
    .filter(Boolean)
    .join("\n");
  return { text: label, live: label === "live", title };
}

const groupClass = (g: string): WordClass => (g === "stuck" ? "s" : g === "working" ? "w" : "q");

function header(e: Engine): Pick<Chrome, "crumbs" | "words"> {
  const a = e.view;
  const data = e.data;
  const p = a.project ? data?.projects.find((x) => x.key === a.project) : undefined;
  const tr = p && a.tree ? p.trees.find((t) => t.id === a.tree) : undefined;
  const past = p && a.tree ? p.history.trees.find((t) => t.id === a.tree) : undefined;
  const kid = past && a.branch ? past.kids.find((k) => k.key === a.branch) : undefined;
  let words: Word[] = [];
  if (data) {
    const c = a.tree
      ? tr
        ? countsOf([{ trees: [tr] }], [])
        : null
      : p
        ? countsOf([p], data.top.filter((x) => x.project === p.key))
        : countsOf(data.projects, data.top);
    words = c ? countWords(c, true) : [];
    if (e.partial) words = words.filter((w) => w[1] !== "w").concat([["reading trees", "q"]]);
    if (!a.project && data.top.some((x) => x.kind === "master")) words.push(["testing master", "w"]);
    if (a.tree) words = words.map(([w, k]) => [k === "s" ? "stuck" : w.endsWith("testing") ? "testing" : w, k]);
    if (a.tree && !words.length && past && !a.branch) words = [[past.text, groupClass(past.group)]];
    if (a.branch) words = kid ? [[kid.text, groupClass(kid.group)]] : [];
  }
  const crumbs: Crumb[] = [{ text: "NucleOS", to: {}, cls: "home", current: !a.project }];
  if (a.project) crumbs.push({ text: p ? p.name : a.project, to: { project: a.project }, cls: a.tree ? "mid" : "", current: !a.tree });
  if (a.project && a.tree)
    crumbs.push({ text: tr ? tr.name : past ? past.name : a.tree, to: { project: a.project, tree: a.tree }, cls: "", current: !a.branch });
  if (a.branch) crumbs.push({ text: kid ? kid.name : a.branch, to: normalRoute(a), cls: "", current: true });
  return { crumbs, words };
}

/** Which window of time the metro shows, and how many finished lines lie before it. */
function range(e: Engine): Chrome["range"] {
  const a = e.view;
  if (!a.project || a.branch || !e.M || e.M.model.level === "none") return null;
  const items = ([["24h", "24 h"], ["3d", "3 d"], ["all", "All"]] as const).map(([key, text]) => ({
    text,
    to: normalRoute({ ...a, range: key === "24h" ? undefined : key, page: undefined }),
    current: (a.range || "24h") === key,
  }));
  return { items, older: e.M.older };
}

export function chromeOf(e: Engine): Chrome {
  const asof = freshness(e);
  return { ...header(e), metro: !!e.view.project, range: range(e), asof, stale: e.stale };
}
