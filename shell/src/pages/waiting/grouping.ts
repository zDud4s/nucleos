import type { WaitingCategory, WaitingItem } from "../../data/waiting-items";

/* The inbox's pure parts: which queue shows which filter, how items group, what stays collapsed. */

export type InboxFilter = "all" | WaitingCategory;

export const FILTERS: readonly { value: InboxFilter; label: string }[] = [
  { value: "all", label: "All" },
  { value: "decisions", label: "Decisions" },
  { value: "approvals", label: "Approvals" },
  { value: "other", label: "Other" },
];

/** §S2.2: `/waiting/$queue` is the same inbox with this filter chosen. `other` is not in `QUEUES`. */
export const QUEUE_FILTER: Record<string, InboxFilter> = {
  decisions: "decisions",
  approvals: "approvals",
  teamActions: "approvals",
  recruits: "approvals",
  git: "approvals",
  wheel: "approvals",
  merges: "other",
  exclusions: "other",
  other: "other",
};

/** The filter a `$queue` pre-selects; `undefined` for a key the table does not know. */
export function filterForQueue(queue: string | undefined): InboxFilter | undefined {
  if (queue === undefined) return "all";
  return Object.prototype.hasOwnProperty.call(QUEUE_FILTER, queue) ? QUEUE_FILTER[queue] : undefined;
}

export const NO_PROJECT = "No project";
/** The storage and match key of the group that has no project. */
export const NO_PROJECT_KEY = "";

export interface InboxGroup {
  key: string;
  label: string;
  rows: WaitingItem[];
}

const keyOf = (item: WaitingItem): string => item.group?.key ?? NO_PROJECT_KEY;

/** Oldest first; an unparseable time sorts last rather than throwing. */
function age(item: WaitingItem): number {
  const t = Date.parse(item.created_at);
  return Number.isNaN(t) ? Number.POSITIVE_INFINITY : t;
}

/**
 * Items of the filter, in groups ordered by their oldest item, "No project" last; rows in a group
 * oldest first. The sort is stable, so equal times keep the daemon's order.
 */
export function groupItems(items: readonly WaitingItem[], filter: InboxFilter): InboxGroup[] {
  const sorted = items.filter((i) => filter === "all" || i.category === filter).sort((a, b) => age(a) - age(b));
  const groups = new Map<string, InboxGroup>();
  for (const item of sorted) {
    const key = keyOf(item);
    const group = groups.get(key) ?? { key, label: item.group?.label ?? NO_PROJECT, rows: [] };
    group.rows.push(item);
    groups.set(key, group);
  }
  const all = [...groups.values()];
  return [...all.filter((g) => g.key !== NO_PROJECT_KEY), ...all.filter((g) => g.key === NO_PROJECT_KEY)];
}

export function countFor(items: readonly WaitingItem[], filter: InboxFilter): number {
  return filter === "all" ? items.length : items.filter((i) => i.category === filter).length;
}

/** Does `?project=` name this group? The key or the label, so a link can use either. */
export function groupMatchesProject(group: Pick<InboxGroup, "key" | "label">, project: string): boolean {
  return group.key === project || group.label === project;
}

/* ------------------------------------------------------------- collapse -- */

const storageKey = (key: string) => `wp-collapsed:${key === NO_PROJECT_KEY ? "none" : key}`;

/** Remembered collapse of one group. Blocked or absent storage means expanded. */
export function readCollapsed(key: string): boolean {
  try {
    return window.localStorage.getItem(storageKey(key)) === "1";
  } catch {
    return false;
  }
}

export function writeCollapsed(key: string, on: boolean): void {
  try {
    if (on) window.localStorage.setItem(storageKey(key), "1");
    else window.localStorage.removeItem(storageKey(key));
  } catch {
    /* storage unavailable */
  }
}
