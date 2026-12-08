import { FilterBar, Select } from "../../ui";
import type { CompactRow } from "./compact";

/* ---------------------------------------------------------- queue filters -- */

/** How long an item must have waited to be shown. */
export type AgeFilter = "1h" | "1d" | "7d";

const AGE_MS: Record<AgeFilter, number> = {
  "1h": 60 * 60 * 1000,
  "1d": 24 * 60 * 60 * 1000,
  "7d": 7 * 24 * 60 * 60 * 1000,
};

const AGE_OPTIONS: { value: AgeFilter; label: string }[] = [
  { value: "1h", label: "Over 1 hour" },
  { value: "1d", label: "Over 1 day" },
  { value: "7d", label: "Over 7 days" },
];

/** What `/waiting/$queue` keeps in its location. Empty and absent are the same claim. */
export interface WaitingQueueSearch {
  project?: string;
  group?: string;
  kind?: string;
  age?: AgeFilter;
}

function someText(raw: unknown): string | undefined {
  return typeof raw === "string" && raw !== "" ? raw : undefined;
}

export function validateWaitingQueueSearch(search: Record<string, unknown>): WaitingQueueSearch {
  const age = someText(search.age);
  return {
    project: someText(search.project),
    group: someText(search.group),
    kind: someText(search.kind),
    age: age !== undefined && age in AGE_MS ? (age as AgeFilter) : undefined,
  };
}

/** The filters as one predicate over a queue's compact rows. */
export function matchesFilters(filters: WaitingQueueSearch, now: number = Date.now()) {
  return (row: CompactRow): boolean => {
    if (filters.group !== undefined && row.group !== filters.group) return false;
    if (filters.kind !== undefined && row.kind !== filters.kind) return false;
    if (filters.age !== undefined) {
      const at = Date.parse(row.at);
      if (Number.isNaN(at) || now - at < AGE_MS[filters.age]) return false;
    }
    return true;
  };
}

/** The distinct values a field takes, sorted, plus the one already chosen even when it is gone. */
function choices(values: (string | null)[], chosen: string | undefined): string[] {
  const set = new Set(values.filter((value): value is string => value !== null && value !== ""));
  if (chosen !== undefined) set.add(chosen);
  return [...set].sort((a, b) => a.localeCompare(b));
}

/**
 * Tree or project, kind and age, above a full queue.
 *
 * The choices come from the queue's own rows, so a filter never offers a value that would
 * empty the list. `onChange` gets the whole next set; the page writes it to the location.
 */
export function WaitingFilters({
  rows,
  filters,
  onChange,
}: {
  rows: CompactRow[];
  filters: WaitingQueueSearch;
  onChange: (next: WaitingQueueSearch) => void;
}) {
  const groups = choices(
    rows.map((row) => row.group),
    filters.group,
  );
  const kinds = choices(
    rows.map((row) => row.kind),
    filters.kind,
  );
  const active = [filters.group, filters.kind, filters.age].filter((value) => value !== undefined).length;
  const set = (patch: WaitingQueueSearch) => onChange({ ...filters, ...patch });

  return (
    <div className="waiting-filters">
      <FilterBar
        label="Filter the queue"
        activeCount={active}
        onClear={() => onChange({ ...filters, group: undefined, kind: undefined, age: undefined })}
      >
        <Select
          density="sm"
          mono
          aria-label="Tree or project"
          value={filters.group ?? ""}
          onChange={(event) => set({ group: someText(event.target.value) })}
        >
          <option value="">All trees and projects</option>
          {groups.map((group) => (
            <option key={group} value={group}>
              {group}
            </option>
          ))}
        </Select>
        <Select
          density="sm"
          aria-label="Kind"
          value={filters.kind ?? ""}
          onChange={(event) => set({ kind: someText(event.target.value) })}
        >
          <option value="">All kinds</option>
          {kinds.map((kind) => (
            <option key={kind} value={kind}>
              {kind}
            </option>
          ))}
        </Select>
        <Select
          density="sm"
          aria-label="Age"
          value={filters.age ?? ""}
          onChange={(event) => set({ age: validateWaitingQueueSearch({ age: event.target.value }).age })}
        >
          <option value="">Any age</option>
          {AGE_OPTIONS.map((option) => (
            <option key={option.value} value={option.value}>
              {option.label}
            </option>
          ))}
        </Select>
      </FilterBar>
    </div>
  );
}
