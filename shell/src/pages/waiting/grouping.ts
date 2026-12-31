import type { WaitingCategory, WaitingItem, WaitingQueue } from "../../data/waiting-items";

/* The inbox's pure parts: what a queue address shows, how items group, what stays collapsed. */

export type InboxFilter = "all" | WaitingCategory;

export const FILTERS: readonly { value: InboxFilter; label: string }[] = [
  { value: "all", label: "All" },
  { value: "decisions", label: "Decisions" },
  { value: "approvals", label: "Approvals" },
  { value: "other", label: "Other" },
];

/** Every queue an item can come from; a `Record` so a new `WaitingQueue` does not compile until listed. */
const QUEUE_KINDS: Record<WaitingQueue, true> = {
  decisions: true,
  approvals: true,
  teamActions: true,
  recruits: true,
  git: true,
  wheel: true,
  merges: true,
  exclusions: true,
};

export interface QueueScope {
  /** Only this queue's items are on the page; absent means every item is. */
  kind?: WaitingQueue;
  /** The filter the page starts on. */
  filter: InboxFilter;
}

/**
 * §S2.2: what `/waiting/$queue` shows. A queue shows its own items and nothing else; `other` is not
 * a queue but the category filter of that name. `undefined` for a key that is neither.
 */
export function scopeForQueue(queue: string | undefined): QueueScope | undefined {
  if (queue === undefined) return { filter: "all" };
  if (queue === "other") return { filter: "other" };
  return Object.prototype.hasOwnProperty.call(QUEUE_KINDS, queue)
    ? { kind: queue as WaitingQueue, filter: "all" }
    : undefined;
}

/** A `?filter=` value, if it names one of the filters. */
export function asFilter(raw: unknown): InboxFilter | undefined {
  return FILTERS.find((f) => f.value === raw)?.value;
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
