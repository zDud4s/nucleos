// §spec novo-frontend

import { AnimatePresence, motion } from "motion/react";
import { rowMotion } from "../lib/motion";
import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { Activity, ChevronDown, ChevronRight, ClipboardCheck, Mail } from "lucide-react";
import { memo, useCallback, useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { isApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import { UI_LOCALE } from "../lib/locale";
import { plural, pluralWord } from "../lib/plural";
import { useNow } from "../lib/useNow";
import { useIsPhone } from "../lib/useIsPhone";
import {
  FEED_KIND_NAMES,
  FEED_LIMIT_MAX,
  FEED_LIST_LIMIT,
  FEED_TIMELINE_CAP,
  boundToRfc3339,
  clampFeedLimit,
  feedIsSearching,
  markFeedSeen,
  newestFeedId,
  readEfficiencySignal,
  readFeedKind,
  rfc3339ToBoundInput,
  useFeed,
  useFeedSeen,
  useFeedTimeline,
  waitReasonFromSummary,
  type FeedEntry,
  type FeedFilters,
  type FeedSeen,
} from "../data/feed";
import { buildSequences, sequenceGravityCounts, type FeedSequence } from "../lib/sequences";
import { clockText } from "../lib/when";
import {
  QUIET_GAP,
  buildFeedDays,
  dayHeading,
  lookedAtOf,
  resolveWindow,
  span,
  stamp,
  type FeedDay,
  type FeedPreset,
  type ResolvedWindow,
} from "../lib/timeline";
import { useProjects, type ProjectSummary } from "../data/system";
import {
  Badge,
  Button,
  Chip,
  ErrorNote,
  Field,
  FilterBar,
  FEED_LANES,
  FilterSheet,
  PageHeader,
  RefusalNote,
  Segmented,
  Skeleton,
  StaleNote,
  Select,
  StateBadge,
  StateView,
  Tip,
  useDelayedLoading,
  feedGravityOf,
  feedGravityTone,
  type FeedGravity,
} from "../ui";
import { DAEMON_NAME } from "../copy";
import { FeedTrace, duration } from "./FeedTrace";
import "./feed.css";

/**
 * The feed: everything the núcleo did, drawn on the time it did it, with every line one gesture
 * away.
 *
 * *A feed entry **is** a notification*. There is no second channel and no toast:
 * this page and the drawer beside it are where a line goes. So the page answers the question a
 * person opens it with — *is everything fine since I looked?* — before it offers the record.
 *
 * Four layers, each an answer at a different depth. The verdict under the title names the window
 * and how many lines went wrong, were held or ask for you. The trace (`FeedTrace.tsx`) shows WHAT
 * RAN AND HOW IT ENDED: a row per job, run or council under its lane, a bar from its first
 * line to its last, and a replay that walks the window back. The sequence selected in it opens
 * underneath, its own lines in order. The list at the bottom is the record — every line, grouped
 * by day, routine folded, every exception a full row.
 *
 * **What you have seen lives in the daemon, and moves when you leave.** On arrival the page
 * snapshots the marker and shades from it for the whole visit, so what was new when you came in
 * stays new while you read it. Leaving the route — or the window going hidden after you had it in
 * front of you — marks through the newest line the page actually showed. A search is a question
 * about the past and moves nothing.
 *
 * The filters live in the **route**, like the run index's, and a search freezes the
 * page: with any of `q` / `kind` / `since` / `until` / `limit` set the núcleo is answering about
 * the past, the poll stops, and the page says so. `project` narrows the live view
 * without freezing it.
 */

/** The seven filters, as the route spells them. */
export interface FeedSearch {
  q?: string;
  kind?: string;
  project?: string;
  since?: string;
  until?: string;
  limit?: string;
}

/**
 * What `/feed` accepts in its search params.
 *
 * Nothing is trusted, and two of the fields are checked harder than the rest:
 * `since` / `until` reach `parse_time_bound`, which answers **400** for
 * anything that is not RFC 3339, and `limit` reaches a `parse::<i64>` that
 * answers 400 for anything that is not a number. A location carrying junk in
 * either would take the whole page down to a refusal, so junk is dropped here
 * instead of being forwarded.
 */
export function validateFeedSearch(search: Record<string, unknown>): FeedSearch {
  return {
    q: searchText(search.q),
    kind: searchText(search.kind),
    project: searchText(search.project),
    since: searchInstant(search.since),
    until: searchInstant(search.until),
    limit: searchLimit(search.limit),
  };
}

function searchText(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed === "" ? undefined : trimmed;
}

function searchInstant(value: unknown): string | undefined {
  const text = searchText(value);
  if (text === undefined) return undefined;
  const at = new Date(text);
  return Number.isNaN(at.getTime()) ? undefined : at.toISOString();
}

function searchLimit(value: unknown): string | undefined {
  const text = searchText(typeof value === "number" ? String(value) : value);
  return text === undefined ? undefined : clampFeedLimit(text);
}

const PRESETS: { value: FeedPreset; label: string }[] = [
  { value: "seen", label: "Since you looked" },
  { value: "day", label: "24 h" },
  { value: "week", label: "7 days" },
];

/** The words for each exceptional gravity, singular and plural. Words only — the tone is the map's. */
const GRAVITY_WORDS: Record<Exclude<FeedGravity, "routine">, [string, string]> = {
  wrong: ["went wrong", "went wrong"],
  held: ["held", "held"],
  asks: ["asks for you", "ask for you"],
};
/** How long the "Marked … seen" line offers its Undo. */
const UNDO_MS = 8000;
/** The `origin` the voice supervisor stamps on the lines it starts. */
const VOICE_ORIGIN = "voice";
const EXCEPTIONS: Exclude<FeedGravity, "routine">[] = ["wrong", "held", "asks"];

export function Feed() {
  const search = useSearch({ strict: false }) as FeedSearch;
  const navigate = useNavigate();
  const client = useQueryClient();
  const filters: FeedFilters = {
    q: search.q,
    kind: search.kind,
    project: search.project,
    since: search.since,
    until: search.until,
    limit: search.limit,
  };
  const searching = feedIsSearching(filters);
  const projects = useProjects();

  // Stable across renders, read through a ref: it is handed to every line of the timeline, and a
  // new function each render would re-render all of them on every poll (`FeedLine` is memoised).
  const filtersNow = useRef(filters);
  filtersNow.current = filters;
  const applyFilters = useCallback(
    (patch: Partial<FeedSearch>) => {
      void navigate({ to: "/feed", search: validateFeedSearch({ ...filtersNow.current, ...patch }) });
    },
    [navigate],
  );
  const backToLive = () =>
    applyFilters({ q: undefined, kind: undefined, since: undefined, until: undefined, limit: undefined });

  /* ----------------------------------------------------- the seen marker -- */

  const seen = useFeedSeen();
  /** The marker as it was when this visit began. `undefined` until the daemon has answered. */
  const [snapshot, setSnapshot] = useState<FeedSeen | null | undefined>(undefined);
  const [range, setRange] = useState<ResolvedWindow | null>(null);
  const [preset, setPreset] = useState<FeedPreset>("seen");

  useEffect(() => {
    if (snapshot !== undefined) return;
    // `isFetchedAfterMount`, not `data`: a cached marker from the last visit is the one this page
    // moved on its way out, and shading from it would call last visit's lines new.
    if (seen.isFetchedAfterMount && seen.data !== undefined) {
      setSnapshot(seen.data);
      setRange(resolveWindow(preset, Date.now(), seen.data));
    } else if (seen.isError) {
      // No marker to be had — an older núcleo, or its database. The window falls back to a day and
      // nothing is shaded, which is true: the page does not know what you have seen.
      setSnapshot(null);
      setRange(resolveWindow(preset, Date.now(), null));
    }
  }, [seen.isFetchedAfterMount, seen.data, seen.isError, snapshot, preset]);

  const snapshotRef = useRef(snapshot);
  snapshotRef.current = snapshot;

  /* ------------------------------------------------------------ the data -- */

  const timeline = useFeedTimeline(
    searching || range === null ? null : { since: new Date(range.start).toISOString() },
  );
  const found = useFeed(filters, { enabled: searching });
  /*
    Clipped to the window asked for: while a new window loads, the previous one is still the query's
    data, and a line from before the new start would be drawn piled against the axis's left edge.
  */
  const rangeStart = range?.start ?? null;
  const allEntries = useMemo(
    () =>
      (timeline.data?.entries ?? []).filter(
        (entry) => rangeStart === null || Date.parse(entry.created_at) >= rangeStart,
      ),
    [timeline.data, rangeStart],
  );

  const ownerFiltered = search.project !== undefined;
  /** The "origin: voice" toggle: client side only, over the lines already fetched. */
  const [voiceOnly, setVoiceOnly] = useState(false);
  const entries = useMemo(
    () =>
      allEntries.filter(
        (entry) => ownsLine(entry, search.project) && (!voiceOnly || entry.origin === VOICE_ORIGIN),
      ),
    [allEntries, search.project, voiceOnly],
  );

  /* ---------------------------------------- marking seen on the way out -- */

  const newestShown = useRef<number | null>(null);
  const hadVisible = useRef(false);
  const posted = useRef<number | null>(null);

  useEffect(() => {
    // Only a live view counts as having shown anything: a search is the past, and a line it
    // happened to return must not mark everything older than it as read.
    if (searching || timeline.data === undefined) return;
    const newest = newestFeedId(entries);
    if (newest !== null && (newestShown.current === null || newest > newestShown.current)) newestShown.current = newest;
    if (typeof document === "undefined" || document.visibilityState === "visible") hadVisible.current = true;
  }, [entries, searching, timeline.data]);

  const flushSeen = useCallback(() => {
    const through = newestShown.current;
    if (!hadVisible.current || through === null) return;
    const floor = Math.max(snapshotRef.current?.through ?? -1, posted.current ?? -1);
    if (through <= floor) return;
    posted.current = through;
    markFeedSeen(through).then(
      (answer) => client.setQueryData(keys.feed.seen, answer),
      () => {
        // The marker stays where it was, which is the safe side: a line shown again is not lost.
        posted.current = null;
      },
    );
  }, [client]);

  useEffect(() => {
    const onVisibility = () => {
      if (document.visibilityState === "hidden") flushSeen();
      else if (newestShown.current !== null) hadVisible.current = true;
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      flushSeen();
    };
  }, [flushSeen]);

  const newestAll = newestFeedId(allEntries);
  const unseenExists =
    !searching && newestAll !== null && (snapshot?.through === null || snapshot === null || newestAll > (snapshot?.through ?? -1));

  /**
   * What "Mark everything seen" just did, held for a few seconds so it can be taken back: the
   * marker as this visit had it, and how many lines the mark covered. The daemon clamps its marker
   * monotonic, so Undo restores the shading of THIS visit and cannot move the stored marker back —
   * the label says so.
   */
  const [undo, setUndo] = useState<{ before: FeedSeen | null; count: number } | null>(null);
  useEffect(() => {
    if (undo === null) return;
    const timer = window.setTimeout(() => setUndo(null), UNDO_MS);
    return () => window.clearTimeout(timer);
  }, [undo]);

  async function markEverythingSeen() {
    if (newestAll === null) return;
    const before = snapshot ?? null;
    const floor = before?.through ?? -1;
    const count = allEntries.filter((entry) => entry.id > floor).length;
    posted.current = newestAll;
    try {
      const answer = await markFeedSeen(newestAll);
      client.setQueryData(keys.feed.seen, answer);
      setSnapshot(answer);
      if (preset === "seen") setRange(resolveWindow("seen", Date.now(), answer));
      setUndo({ before, count });
      setSaid(`${plural(count, "line")} marked seen`);
    } catch {
      posted.current = null;
      setSaid(`the ${DAEMON_NAME} did not take the mark: nothing changed`);
    }
  }

  function undoMarkSeen() {
    if (undo === null) return;
    setSnapshot(undo.before);
    if (preset === "seen") setRange(resolveWindow("seen", Date.now(), undo.before));
    setUndo(null);
    setSaid("mark undone for this visit");
  }

  /* --------------------------------------------------------- the trace -- */

  const sequences = useMemo(() => buildSequences(entries), [entries]);
  /** The tally pressed in the verdict, dimming every row that has no line of its gravity. */
  const [filter, setFilter] = useState<FeedGravity | null>(null);
  /**
   * The sequence open under the trace. `undefined` until somebody chooses — and until then it is
   * the newest one that went wrong, was held or asks for you, so the page opens on the thing most
   * likely to be the reason it was opened.
   */
  const [chosen, setChosen] = useState<string | null | undefined>(undefined);
  /** The replay's playhead, or `null` at rest on now. */
  const [at, setAt] = useState<number | null>(null);
  const [said, setSaid] = useState("");

  /** The newest sequence holding a line of `gravity` — or, with `null`, of any exceptional one. */
  const newestWith = (gravity: FeedGravity | null): FeedSequence | null => {
    let best: FeedSequence | null = null;
    for (const sequence of sequences) {
      const weighs =
        gravity === null
          ? sequence.gravity !== "routine"
          : sequence.lines.some((line) => feedGravityOf(line.kind) === gravity);
      if (weighs && (best === null || sequence.last > best.last)) best = sequence;
    }
    return best;
  };
  const selectedKey = chosen === undefined ? (newestWith(null)?.key ?? null) : chosen;
  const selected = sequences.find((sequence) => sequence.key === selectedKey) ?? null;

  function choosePreset(next: FeedPreset) {
    setPreset(next);
    setChosen(undefined);
    setFilter(null);
    setAt(null);
    if (snapshot !== undefined) setRange(resolveWindow(next, Date.now(), snapshot));
    if (searching) backToLive();
  }

  /* ------------------------------------------------ announcing new lines -- */

  const announcedThrough = useRef<{ start: number; id: number | null } | null>(null);
  useEffect(() => {
    if (searching || range === null || timeline.data === undefined) return;
    const newest = newestFeedId(entries);
    const last = announcedThrough.current;
    if (last === null || last.start !== range.start) {
      announcedThrough.current = { start: range.start, id: newest };
      return;
    }
    if (newest !== null && (last.id === null || newest > last.id)) {
      const fresh = entries.filter((entry) => last.id === null || entry.id > last.id).length;
      setSaid(plural(fresh, "new line"));
      announcedThrough.current = { start: range.start, id: newest };
    }
  }, [entries, range, searching, timeline.data]);

  /* ------------------------------------------------------------- render -- */

  const now = useFeedNow(searching ? found.data : timeline.data);
  const lookedAt = lookedAtOf(snapshot);
  const counts = sequenceGravityCounts(sequences);

  const headline = searching
    ? searchHeadline(found.data, filters)
    : range === null || timeline.data === undefined
      ? undefined
      : (
          <Verdict
            window={windowSentence(range, now)}
            counts={counts}
            pressed={filter}
            onPress={(gravity) => {
              if (filter === gravity) {
                setFilter(null);
                return;
              }
              setFilter(gravity);
              const newest = newestWith(gravity);
              if (newest !== null) setChosen(newest.key);
            }}
          />
        );

  return (
    <>
      <PageHeader title="Feed" headline={headline} />

      <div className="feed-tools">
        {/* No segment is pressed while a search is showing: the window does not apply to it. */}
        <Segmented<FeedPreset | "">
          label="Window"
          value={searching ? "" : preset}
          options={PRESETS}
          onChange={(next) => {
            if (next !== "") choosePreset(next);
          }}
        />
        {!searching && (
          <Chip pressed={voiceOnly} onToggle={() => setVoiceOnly(!voiceOnly)}>
            origin: voice
          </Chip>
        )}
        {unseenExists && (
          <Button variant="quiet" onClick={() => void markEverythingSeen()}>
            Mark everything seen
          </Button>
        )}
        {undo !== null && (
          <span className="feed-undo">
            Marked {plural(undo.count, "line")} seen.
            <Button variant="quiet" onClick={undoMarkSeen} title="Restores the shading for this visit; the stored marker stays put">
              Undo
            </Button>
          </span>
        )}
        <FeedSearchForm filters={filters} projects={projects.data} onChange={applyFilters} />
      </div>

      <p className="sr-only" aria-live="polite">
        {said}
      </p>

      {searching ? (
        <SearchResults query={found} filters={filters} now={now} onFilter={applyFilters} onBack={backToLive} />
      ) : (
        <LiveView
          range={range}
          timeline={timeline}
          entries={entries}
          sequences={sequences}
          selected={selected}
          onSelect={setChosen}
          filter={filter}
          at={at}
          onAt={setAt}
          now={now}
          lookedAt={lookedAt}
          seenThrough={snapshot?.through ?? null}
          ownerFiltered={ownerFiltered}
          owner={search.project ?? null}
          onFilter={applyFilters}
          onEveryScope={() => applyFilters({ project: undefined })}
          onWiden={preset === "week" ? null : () => choosePreset("week")}
        />
      )}
    </>
  );
}

/* ---------------------------------------------------------------- verdict -- */

/**
 * The sentence under the title: the window, then what in it wants a look.
 *
 * Each count is a toggle on the trace — pressed, it dims every row without a line of that gravity
 * and opens the newest one that has one — so "2 went wrong" is answered by the rows it counts. A
 * count of zero is left out rather than said, and when all three are zero the sentence says so
 * plainly: "nothing went wrong" is the answer most visits come for, and it should not have to be
 * inferred from an absence.
 *
 * The small mark before each count is the key to the trace — the same solid mark, in the same
 * tone — so a reader learns what a red dot means from the sentence that counts them.
 */
function Verdict({
  window: windowText,
  counts,
  pressed,
  onPress,
}: {
  window: string;
  counts: Record<FeedGravity, number>;
  pressed: FeedGravity | null;
  onPress: (gravity: FeedGravity) => void;
}) {
  const parts: ReactNode[] = [];
  for (const gravity of EXCEPTIONS) {
    const n = counts[gravity];
    if (n === 0) continue;
    parts.push(
      <button
        key={gravity}
        type="button"
        className="feed-verdict-count"
        aria-pressed={pressed === gravity}
        onClick={() => onPress(gravity)}
      >
        <svg className="feed-verdict-key" width="10" height="10" aria-hidden="true">
          <circle className={`ui-mark-${feedGravityTone(gravity)}`} cx="5" cy="5" r="4" />
        </svg>
        <span className="feed-verdict-n">{n}</span> {GRAVITY_WORDS[gravity][n === 1 ? 0 : 1]}
      </button>,
    );
  }
  const total = counts.wrong + counts.held + counts.asks + counts.routine;
  return (
    <span className="feed-verdict">
      <span className="feed-verdict-item">
        <span className="feed-verdict-window">{windowText}</span>
        <span className="feed-verdict-dot" aria-hidden="true">
          ·
        </span>
      </span>
      {total === 0 ? (
        <Separated>
          <span>the machine wrote nothing</span>
        </Separated>
      ) : (
        <>
          {parts.length === 0 ? (
            <Separated>
              <span>nothing went wrong</span>
            </Separated>
          ) : (
            parts.map((part, index) => <Separated key={index}>{part}</Separated>)
          )}
          {counts.routine > 0 && (
            <Separated>
              <span>
                <span className="feed-verdict-n">{counts.routine}</span> routine
              </span>
            </Separated>
          )}
        </>
      )}
    </span>
  );
}

// The dot trails the item before it, so a wrapped line can never start with a stray dot; the
// last item drops it (see `.feed-verdict-item:last-child`).
function Separated({ children }: { children: ReactNode }) {
  return (
    <span className="feed-verdict-item">
      {children}
      <span className="feed-verdict-dot" aria-hidden="true">
        ·
      </span>
    </span>
  );
}

/** How the window was arrived at, in words — including the clamps, which are never silent. */
function windowSentence(range: ResolvedWindow, now: number): string {
  const looked = range.lookedAt;
  switch (range.basis) {
    case "marker":
      return `Since you looked · ${stamp(looked ?? range.start, now)}`;
    case "min":
      return `Last 12 h · you looked at ${stamp(looked ?? now, now)}`;
    case "max":
      return `Last 7 days · you last looked ${dayHeading(looked ?? range.start, now).date}`;
    case "unmarked":
      return "Last 24 h · nothing marked seen yet";
    default:
      return range.preset === "week" ? "Last 7 days" : "Last 24 h";
  }
}

function searchHeadline(rows: FeedEntry[] | undefined, filters: FeedFilters): string | undefined {
  if (rows === undefined) return undefined;
  const what = filters.q !== undefined ? ` matching “${filters.q}”` : "";
  if (rows.length === 0) return `Search · nothing${what}`;
  return `Search · ${plural(rows.length, "line")}${what}`;
}

/* ------------------------------------------------------------------ search -- */

/**
 * One search field, and the rest of the filters behind "More".
 *
 * The field is what a person reaches for; kind, owner, dates and a limit are what a person
 * debugging reaches for, and they are one gesture away rather than seven controls on every visit.
 * They open by themselves when the route already carries one, so a shared link never hides the
 * filter that shaped it.
 *
 * Every field commits together, on Enter or on "Apply", and nothing commits on change:
 * a `datetime-local` fires `onChange` as soon as any segment completes, so the page
 * would navigate half-way through typing a date. The form is read whole.
 *
 * The form is `display: contents`, so the field sits in the toolbar's row and the panel opens
 * across the whole width under it — while every control is still one form, submitted together.
 */
function FeedSearchForm({
  filters,
  projects,
  onChange,
}: {
  filters: FeedFilters;
  projects: ProjectSummary[] | undefined;
  onChange: (patch: Partial<FeedSearch>) => void;
}) {
  const panelId = useId();
  const fieldId = useId();
  const carries =
    filters.kind !== undefined ||
    filters.project !== undefined ||
    filters.since !== undefined ||
    filters.until !== undefined ||
    filters.limit !== undefined;
  const [open, setOpen] = useState(carries);
  const phone = useIsPhone();
  /** The filters in force, one chip each, so a closed panel still says what shaped the page. */
  const active: { key: keyof FeedSearch; label: string }[] = [];
  if (filters.kind !== undefined) active.push({ key: "kind", label: `kind: ${filters.kind}` });
  if (filters.project !== undefined) active.push({ key: "project", label: `project: ${filters.project}` });
  if (filters.since !== undefined)
    active.push({ key: "since", label: `since ${rfc3339ToBoundInput(filters.since).replace("T", " ")}` });
  if (filters.until !== undefined)
    active.push({ key: "until", label: `until ${rfc3339ToBoundInput(filters.until).replace("T", " ")}` });
  if (filters.limit !== undefined) active.push({ key: "limit", label: `limit ${filters.limit}` });

  return (
    <form
      className="feed-search"
      onSubmit={(event) => {
        event.preventDefault();
        const form = new FormData(event.currentTarget);
        const read = (name: string) => {
          const value = form.get(name);
          return typeof value === "string" ? value : undefined;
        };
        // On a phone this form holds only the text: the other filters live in the Filtro
        // sheet, and a search must not clear what the sheet set.
        if (phone) {
          onChange({ q: read("q") });
          return;
        }
        onChange({
          q: read("q"),
          kind: read("kind"),
          project: read("project"),
          since: boundToRfc3339(read("since") ?? ""),
          until: boundToRfc3339(read("until") ?? ""),
          limit: read("limit"),
        });
      }}
    >
      <div className="feed-search-bar" role="search" aria-label="Search the feed">
        <Field label="Search the feed" labelHidden>
          <input name="q" type="search" defaultValue={filters.q ?? ""} key={filters.q ?? ""} placeholder="Search the feed" />
        </Field>
        {phone ? (
          <FilterSheet
            active={active.length}
            onClear={() =>
              onChange({ kind: undefined, project: undefined, since: undefined, until: undefined, limit: undefined })
            }
          >
            <form
              className="feed-filters feed-filters-sheet"
              onSubmit={(event) => {
                // The portal's submit would otherwise bubble through React to the search form.
                event.preventDefault();
                event.stopPropagation();
                const form = new FormData(event.currentTarget);
                const read = (name: string) => {
                  const value = form.get(name);
                  return typeof value === "string" ? value : undefined;
                };
                onChange({
                  kind: read("kind"),
                  project: read("project"),
                  since: boundToRfc3339(read("since") ?? ""),
                  until: boundToRfc3339(read("until") ?? ""),
                  limit: read("limit"),
                });
              }}
            >
              <FeedFilterFields fieldId={`${fieldId}-sheet`} filters={filters} projects={projects} />
              <div className="feed-filter-submit">
                <Button type="submit">Apply</Button>
              </div>
            </form>
          </FilterSheet>
        ) : (
          <button
            type="button"
            className="feed-search-more"
            aria-expanded={open}
            aria-controls={panelId}
            onClick={() => setOpen(!open)}
          >
            More
            <ChevronDown className="feed-search-chevron" size={14} aria-hidden="true" />
          </button>
        )}
      </div>

      {active.length > 0 ? (
        <div className="feed-active-filters">
        <FilterBar
          label="Active filters"
          activeCount={active.length}
          onClear={() =>
            onChange({ kind: undefined, project: undefined, since: undefined, until: undefined, limit: undefined })
          }
        >
          {active.map((item) => (
            <Chip key={item.key} pressed onToggle={() => onChange({ [item.key]: undefined })}>
              {item.label}
            </Chip>
          ))}
        </FilterBar>
        </div>
      ) : null}

      {/* On a phone the same fields live in the Filtro sheet, so the panel is not mounted. */}
      {phone ? null : (
        <div className="feed-filters" id={panelId} hidden={!open}>
          <FeedFilterFields fieldId={fieldId} filters={filters} projects={projects} />

          <div className="feed-filter-submit">
            <Button type="submit">Apply</Button>
          </div>
        </div>
      )}
    </form>
  );
}

/** The five filter controls, shared by the desktop panel and the phone's Filtro sheet. */
function FeedFilterFields({
  fieldId,
  filters,
  projects,
}: {
  fieldId: string;
  filters: FeedFilters;
  projects: ProjectSummary[] | undefined;
}) {
  return (
    <>
      <div className="feed-filter">
        <label htmlFor={`${fieldId}-kind`}>Kind</label>
        {/* A `datalist` and not a `select`: the núcleo writes kinds this shell
            has never heard of — `email_<class>` is configuration — so the list
            has to suggest without refusing anything. */}
        <input
          id={`${fieldId}-kind`}
          name="kind"
          list={`${fieldId}-kind-options`}
          defaultValue={filters.kind ?? ""}
          key={filters.kind ?? ""}
          placeholder="any kind"
        />
        <datalist id={`${fieldId}-kind-options`}>
          {FEED_KIND_NAMES.map((kind) => (
            <option key={kind} value={kind} />
          ))}
        </datalist>
      </div>

      <div className="feed-filter">
        <label htmlFor={`${fieldId}-project`}>Project</label>
        <Select
          id={`${fieldId}-project`}
          name="project"
          defaultValue={filters.project ?? ""}
          key={filters.project ?? ""}
        >
          <option value="">every scope</option>
          {(projects ?? []).map((project) => (
            <option key={project.project_id} value={project.project_id}>
              {project.project_id}
            </option>
          ))}
        </Select>
      </div>

      <div className="feed-filter">
        <label htmlFor={`${fieldId}-since`}>Since</label>
        <input
          id={`${fieldId}-since`}
          name="since"
          type="datetime-local"
          /** The browser's date placeholder follows the element language, for both bounds. */
          lang={UI_LOCALE}
          defaultValue={rfc3339ToBoundInput(filters.since)}
          key={filters.since ?? ""}
        />
      </div>

      <div className="feed-filter">
        <label htmlFor={`${fieldId}-until`}>Until</label>
        <input
          id={`${fieldId}-until`}
          name="until"
          type="datetime-local"
          lang={UI_LOCALE}
          defaultValue={rfc3339ToBoundInput(filters.until)}
          key={filters.until ?? ""}
        />
      </div>

      <div className="feed-filter feed-filter-narrow">
        <label htmlFor={`${fieldId}-limit`}>Limit</label>
        <input
          id={`${fieldId}-limit`}
          name="limit"
          type="number"
          min={1}
          max={FEED_LIMIT_MAX}
          defaultValue={filters.limit ?? ""}
          key={filters.limit ?? ""}
          placeholder={String(FEED_LIST_LIMIT)}
        />
      </div>
    </>
  );
}

function SearchResults({
  query,
  filters,
  now,
  onFilter,
  onBack,
}: {
  query: ReturnType<typeof useFeed>;
  filters: FeedFilters;
  now: number;
  onFilter: (patch: Partial<FeedSearch>) => void;
  onBack: () => void;
}) {
  const rows = query.data;
  const showSkeleton = useDelayedLoading(rows === undefined && !query.isError);
  const days = useMemo(
    () =>
      buildFeedDays(rows ?? [], {
        // A search answers with exactly the lines asked for, so none of them is folded away.
        isRoutine: () => false,
        seenThrough: null,
        lookedAt: null,
        gapAfter: Infinity,
      }),
    [rows],
  );

  return (
    <>
      <p className="feed-frozen">
        <span className="feed-frozen-text">
          Search · the page has stopped refreshing
          <Tip
            name="Why the page stopped refreshing"
            tip={`A search is a question about the past: the ${DAEMON_NAME} answers it once, so the page stops polling. Back to live resumes it.`}
          />
        </span>
        <Button intent="go" onClick={onBack}>
          Back to live
        </Button>
      </p>

      {query.isError && rows !== undefined && <StaleNote dataUpdatedAt={query.dataUpdatedAt} />}
      {query.isError && rows === undefined && (
        <FeedError error={query.error} onRetry={() => void query.refetch()} />
      )}
      {rows === undefined && !query.isError && showSkeleton && (
        <Skeleton label="Searching the feed…" variant="row" count={4} />
      )}
      {rows !== undefined && rows.length === 0 && (
        <StateView kind="empty" title="Nothing matches this search" action={<Button onClick={onBack}>Clear search</Button>} />
      )}
      {rows !== undefined && rows.length > 0 && (
        <>
          <FeedDays days={days} now={now} onFilter={onFilter} label="Search results" level={2} />
          <p
            className="feed-end"
            title={
              filters.limit === undefined && rows.length >= FEED_LIST_LIMIT
                ? `A search stops at ${FEED_LIST_LIMIT} unless it is given a limit, up to ${FEED_LIMIT_MAX}`
                : undefined
            }
          >
            {rows.length === 1 ? "That is the one line" : `That is all ${rows.length} lines`} this search returned.
          </p>
        </>
      )}
    </>
  );
}

/* -------------------------------------------------------------------- live -- */

interface LiveViewProps {
  range: ResolvedWindow | null;
  timeline: ReturnType<typeof useFeedTimeline>;
  entries: FeedEntry[];
  sequences: FeedSequence[];
  selected: FeedSequence | null;
  onSelect: (key: string | null) => void;
  filter: FeedGravity | null;
  at: number | null;
  onAt: (at: number | null) => void;
  now: number;
  lookedAt: number | null;
  seenThrough: number | null;
  ownerFiltered: boolean;
  owner: string | null;
  onFilter: (patch: Partial<FeedSearch>) => void;
  onEveryScope: () => void;
  onWiden: (() => void) | null;
}

function LiveView(props: LiveViewProps) {
  const { range, timeline, entries, sequences, selected, now, lookedAt, seenThrough, ownerFiltered, owner } = props;
  const data = timeline.data;
  const empty = data !== undefined && entries.length === 0;
  /*
    Whether an empty window is a quiet machine or a machine that has never written a line. The
    listing is the cheapest way to ask — its newest fifty, any scope — and it is only asked while
    the window is empty and nothing narrows it, which is the only time the answer changes a word.
  */
  const history = useFeed({}, { enabled: empty && !ownerFiltered });
  const showSkeleton = useDelayedLoading(!(timeline.isError && data === undefined) && (range === null || data === undefined));
  const days = useMemo(
    () =>
      buildFeedDays(entries, {
        isRoutine: (entry) => feedGravityOf(entry.kind) === "routine",
        seenThrough,
        lookedAt,
        gapAfter: ownerFiltered ? Infinity : QUIET_GAP,
      }),
    [entries, seenThrough, lookedAt, ownerFiltered],
  );

  if (timeline.isError && data === undefined) {
    return <FeedError error={timeline.error} onRetry={() => void timeline.refetch()} />;
  }
  if (range === null || data === undefined) {
    return showSkeleton ? <Skeleton label="Reading the feed…" variant="row" count={6} /> : null;
  }

  if (empty && !ownerFiltered && history.data !== undefined && history.data.length === 0) {
    return (
      <StateView
        kind="empty"
        title="Nothing has happened yet"
        detail={`Everything the ${DAEMON_NAME} does on its own writes a line here`}
        action={
          <span className="feed-teach-actions">
            <Link to="/runs" className="feed-link">
              Start a run
            </Link>
            <Link to="/autopilot" className="feed-link">
              Turn on autopilot
            </Link>
          </span>
        }
      />
    );
  }

  // The oldest line the list ends on. Taken as a minimum rather than the first element, so it does
  // not lean on the order lines arrive in.
  const oldest = entries.length > 0 ? Math.min(...entries.map((entry) => Date.parse(entry.created_at))) : null;
  const newestElsewhere = history.data?.[0];

  return (
    <>
      {timeline.isError && <StaleNote dataUpdatedAt={timeline.dataUpdatedAt} />}
      {data.truncated && (
        <p className="feed-truncated" role="status">
          This window holds more than {FEED_TIMELINE_CAP.toLocaleString(UI_LOCALE)} lines
          <Tip
            name="About the line cap"
            tip={`Only the newest ${FEED_TIMELINE_CAP.toLocaleString(UI_LOCALE)} are drawn. A narrower window shows the rest: 24 h, or a search between two dates.`}
          />
        </p>
      )}

      {ownerFiltered && (
        <p className="feed-narrowed">
          <span className="feed-narrowed-what">
            Showing only {owner ?? "one owner"} · <span className="feed-narrowed-n">{entries.length}</span>{" "}
            {pluralWord(entries.length, "line")}
          </span>
          <Button variant="quiet" onClick={props.onEveryScope}>
            Show every scope
          </Button>
        </p>
      )}

      {empty ? (
        <StateView
          kind="empty"
          title={
            ownerFiltered
              ? `Nothing from ${owner ?? "this owner"} in this window`
              : "The machine was quiet in this window"
          }
          detail={
            !ownerFiltered && newestElsewhere !== undefined
              ? `The last line was written ${stamp(Date.parse(newestElsewhere.created_at), now)}`
              : undefined
          }
          action={props.onWiden === null ? undefined : <Button onClick={props.onWiden}>Widen to 7 days</Button>}
        />
      ) : (
        <>
          <FeedTrace
            sequences={sequences}
            start={range.start}
            now={now}
            title={traceTitle(range)}
            at={props.at}
            onAt={props.onAt}
            selected={selected?.key ?? null}
            onSelect={props.onSelect}
            filter={props.filter}
          />

          {selected !== null && <SequenceDetail sequence={selected} time={props.at ?? now} now={now} />}

          <h2 className="feed-every">Every line</h2>
          <FeedDays days={days} now={now} onFilter={props.onFilter} label="Lines in this window" level={3} />
          <p className="feed-end">
            {data.truncated
              ? `That is the newest ${FEED_TIMELINE_CAP.toLocaleString(UI_LOCALE)} lines in this window.`
              : "That is everything in this window."}
            {oldest !== null && <span className="feed-end-oldest">oldest line · {stamp(oldest, now)}</span>}
            {props.onWiden !== null && (
              <Button variant="quiet" onClick={props.onWiden}>
                Widen to 7 days
              </Button>
            )}
          </p>
        </>
      )}
    </>
  );
}

/** The trace's name for its window: the preset, as the reader chose it. */
function traceTitle(range: ResolvedWindow): string {
  switch (range.basis) {
    case "marker":
    case "min":
      return "Since you looked";
    case "max":
      return "Last 7 days";
    case "unmarked":
      return "Last 24 h";
    default:
      return range.preset === "week" ? "Last 7 days" : "Last 24 h";
  }
}

/* ----------------------------------------------------------------- detail -- */

/**
 * The sequence selected in the trace, read line by line.
 *
 * Its own lines in the order they were written, with the kind badged only where the line was an
 * exception — the routine ones say their kind in muted words, so the badge column is a column of
 * the moments that mattered. While the replay stands in the past, the lines not yet written are
 * faded rather than hidden: the detail is where a person reads what happened next.
 *
 * Beside it, the facts a row cannot hold: whose it was, how long it took, how many attempts, and
 * the one door to where it can be acted on.
 */
function SequenceDetail({ sequence, time, now }: { sequence: FeedSequence; time: number; now: number }) {
  const headingId = useId();
  const lane = FEED_LANES.find((row) => row.id === sequence.lane)?.label ?? sequence.lane;
  const n = sequence.lines.length;
  const newest = sequence.lines[n - 1];
  const until = n > 1 || sequence.open ? ` → ${sequence.open ? "still open" : stamp(sequence.last, now)}` : "";

  return (
    <section className="feed-detail" aria-labelledby={headingId}>
      <div className="feed-detail-main">
        <h2 className="feed-detail-title" id={headingId}>
          <span className="feed-detail-name">{sequence.name}</span>
          <KindBadge kind={newest.kind} />
        </h2>
        <p className="feed-detail-sub">
          {lane} · {plural(n, "line")} · {stamp(sequence.start, now)}
          {until}
        </p>
        <ol className="feed-detail-lines">
          {sequence.lines.map((line) => {
            const written = Date.parse(line.created_at);
            const routine = feedGravityOf(line.kind) === "routine";
            return (
              <li key={line.id} className={written > time ? "feed-detail-line feed-detail-later" : "feed-detail-line"}>
                <time className="feed-detail-time" dateTime={line.created_at}>
                  {clockText(written)}
                </time>
                <span className="feed-detail-kind">
                  {routine ? (
                    <span className="feed-detail-kind-words">{readFeedKind(line.kind)?.label ?? line.kind}</span>
                  ) : (
                    <KindBadge kind={line.kind} />
                  )}
                </span>
                <span className="feed-detail-summary">{line.summary}</span>
              </li>
            );
          })}
        </ol>
      </div>
      <aside className="feed-detail-side" aria-label={`About ${sequence.name}`}>
        <dl className="feed-detail-facts">
          <dt>Owner</dt>
          <dd className="feed-detail-mono">{sequence.owner ?? "the machine itself"}</dd>
          <dt>{sequence.family === "series" ? "Lines" : "Lasted"}</dt>
          <dd className="feed-detail-mono">{sequenceOpenPhrase(sequence, now)}</dd>
          {sequence.attempts !== null && (
            <>
              <dt>Attempts</dt>
              <dd className="feed-detail-mono">{sequence.attempts}</dd>
            </>
          )}
          <SequenceDoor sequence={sequence} />
        </dl>
      </aside>
    </section>
  );
}

function sequenceOpenPhrase(sequence: FeedSequence, now: number): string {
  const said = duration(sequence, now);
  return sequence.open ? `${said} so far` : said;
}

/** Where the sequence can be acted on, when that place exists — the same doors a line carries. */
function SequenceDoor({ sequence }: { sequence: FeedSequence }) {
  const asks = [...sequence.lines].reverse().find((line) => line.kind === "promotion_ready" || line.kind === "email_urgent");
  const run = sequence.family === "run" ? Number(sequence.key.slice(4)) : ([...sequence.lines].reverse().find((line) => line.run_id !== null)?.run_id ?? null);
  const door =
    asks !== undefined ? (
      <LineLink entry={asks} />
    ) : run !== null && Number.isFinite(run) ? (
      <Link to={`/runs/${run}`} className="feed-link feed-link-run">
        run {run}
      </Link>
    ) : null;
  if (door === null) return null;
  return (
    <>
      <dt>Go</dt>
      <dd>{door}</dd>
    </>
  );
}

/* -------------------------------------------------------------------- list -- */

function FeedDays({
  days,
  now,
  onFilter,
  label,
  level,
}: {
  days: FeedDay[];
  now: number;
  onFilter: (patch: Partial<FeedSearch>) => void;
  label: string;
  /** A day heading's rank: under "Every line" in the live view, the page's own sections in a search. */
  level: 2 | 3;
}) {
  const Heading = level === 2 ? "h2" : "h3";
  return (
    <div className="feed-days" aria-label={label} role="region">
      {days.map((day) => {
        const heading = dayHeading(day.at, now);
        const headingId = `feed-day-${day.key}`;
        return (
          <section key={day.key} className="feed-day" aria-labelledby={headingId}>
            <Heading className="feed-day-head" id={headingId}>
              <span className="feed-day-title">{heading.title}</span>
              <span className="feed-day-date">{heading.date}</span>
            </Heading>
            {/* Enter only: a line that arrives with a poll fades in, and the first mount stays still
                (`initial={false}`). No exit and no layout: a filter change swaps the whole list, and
                holding every old line for an exit would double it on screen, and a layout pass
                over a list this long is not cheap. */}
            <ol className="feed-day-lines">
              <AnimatePresence initial={false}>
              {day.items.map((item) => {
                switch (item.type) {
                  case "line":
                    return (
                      <FeedLine key={item.entry.id} entry={item.entry} onFilter={onFilter} />
                    );
                  case "routine":
                    return (
                      <RoutineFold key={item.key} entries={item.entries} onFilter={onFilter} />
                    );
                  case "gap":
                    return (
                      <li key={`gap-${item.from}`} className="feed-gap">
                        quiet for {spokenSpan(item.to - item.from)} · {clockText(item.from)} → {clockText(item.to)}
                      </li>
                    );
                  case "seen":
                    return (
                      <li key="seen" className="feed-seen">
                        <span className="feed-seen-text">
                          you looked here{item.at === null ? "" : ` · ${stamp(item.at, now)}`}
                        </span>
                      </li>
                    );
                }
              })}
              </AnimatePresence>
            </ol>
          </section>
        );
      })}
    </div>
  );
}

/**
 * Consecutive routine lines, folded into one row.
 *
 * The kinds are named in the fold so a reader can decide whether to open it without opening it —
 * "5 routine · job started, worktree released" says what kind of ordinary it was.
 */
function RoutineFold({
  entries,
  onFilter,
}: {
  entries: FeedEntry[];
  onFilter: (patch: Partial<FeedSearch>) => void;
}) {
  const [shown, setOpen] = useState(false);
  const bodyId = useId();
  const kinds = [...new Set(entries.map((entry) => readFeedKind(entry.kind)?.label ?? entry.kind))];
  const named = kinds.length > 4 ? `${kinds.slice(0, 4).join(", ")} and ${kinds.length - 4} more` : kinds.join(", ");
  const newest = Date.parse(entries[0].created_at);

  return (
    <li className="feed-routine">
      <time className="feed-line-time" dateTime={entries[0].created_at}>
        {clockText(newest)}
      </time>
      <button
        type="button"
        className="feed-routine-toggle"
        aria-expanded={shown}
        aria-controls={bodyId}
        onClick={() => setOpen(!shown)}
      >
        <ChevronRight className="feed-routine-chevron" size={14} aria-hidden="true" />
        <span className="feed-routine-n">{entries.length} routine</span>
        <span className="feed-routine-kinds">{named}</span>
      </button>
      <ol className="feed-routine-lines" id={bodyId} hidden={!shown}>
        {shown &&
          entries.map((entry) => (
            <FeedLine key={entry.id} entry={entry} onFilter={onFilter} />
          ))}
      </ol>
    </li>
  );
}

/**
 * Memoised: the timeline holds up to `FEED_TIMELINE_CAP` lines and polls every few seconds, and a
 * poll that lands one new line should not re-render the other thousands. A line's entry is the same
 * object across polls (the query's structural sharing keeps it), and `onFilter` is stable.
 */
const FeedLine = memo(function FeedLine({
  entry,
  onFilter,
}: {
  entry: FeedEntry;
  onFilter: (patch: Partial<FeedSearch>) => void;
}) {
  const waiting = entry.kind === "job_waiting" ? waitReasonFromSummary(entry.summary) : null;
  const efficiency = entry.kind === "token_efficiency" ? readEfficiencySignal(entry.summary) : null;
  const routine = feedGravityOf(entry.kind) === "routine";
  return (
    <motion.li
      className={routine ? "feed-line feed-line-routine" : "feed-line"}
      initial={rowMotion.initial}
      animate={rowMotion.animate}
    >
      <time className="feed-line-time" dateTime={entry.created_at}>
        {clockText(Date.parse(entry.created_at))}
      </time>
      <div className="feed-line-kind">
        <KindBadge kind={entry.kind} short />
        {/* One kind, five situations — and budget and slot contention ask for
            opposite answers. The reading comes from the one non-collapsing map
            rather than from this page. */}
        {waiting !== null && <StateBadge domain="wait_reason" state={waiting} />}
        {entry.origin === VOICE_ORIGIN && (
          <Badge tone="info" title="started by the voice supervisor">
            voice
          </Badge>
        )}
      </div>
      <div className="feed-line-body">
        <p className="feed-line-summary" title={entry.summary}>
          {entry.summary}
        </p>
        {efficiency !== null && (
          <p className="feed-line-observation" title={`${efficiency.signal} ${efficiency.cause}`}>
            <span className="feed-line-signal">{efficiency.signal}</span>
            <span className="feed-line-cause">{efficiency.cause}</span>
          </p>
        )}
        <p className="feed-line-meta">
          <Owner entry={entry} onFilter={onFilter} />
          <LineLink entry={entry} />
        </p>
      </div>
    </motion.li>
  );
});

/**
 * Where a line can be acted on, when that place exists.
 *
 * A run is a route of its own. The two lines that ask something of you each have a page where
 * the asking is answered — a promotion is decided in Autopilot, an urgent e-mail is read in Mail —
 * and a row that named the question without the door would send somebody hunting for it.
 */
function LineLink({ entry }: { entry: FeedEntry }) {
  if (entry.kind === "promotion_ready") {
    return (
      <Link to="/autopilot" className="feed-link feed-link-action" aria-label="Review in Autopilot" title="Review in Autopilot">
        <ClipboardCheck aria-hidden="true" size={16} strokeWidth={2} />
      </Link>
    );
  }
  if (entry.kind === "email_urgent") {
    return (
      <Link to="/mail" className="feed-link feed-link-action" aria-label="Open Mail" title="Open Mail">
        <Mail aria-hidden="true" size={16} strokeWidth={2} />
      </Link>
    );
  }
  if (entry.run_id !== null) {
    return (
      <Link
        to={`/runs/${entry.run_id}`}
        className="feed-link feed-link-action feed-link-run"
        aria-label={`run ${String(entry.run_id)}`}
        title={`run ${String(entry.run_id)}`}
      >
        <Activity aria-hidden="true" size={16} strokeWidth={2} />
      </Link>
    );
  }
  return null;
}

const FAMILY_WORD: Record<string, string> = { vcs: "git", email: "mail", worktree: "tree" };
const OUTCOME_WORD: Record<string, string> = {
  finished: "done",
  settled: "done",
  completed: "done",
  final: "failed",
};

/** Two short words, family and outcome ("job done", "git done"), for the narrow embedded pill. */
function shortKindLabel(kind: string): string {
  const parts = kind.split(/[_.]/);
  const family = parts[0] ?? kind;
  const last = parts[parts.length - 1] ?? kind;
  if (parts.length < 2) return family;
  return `${FAMILY_WORD[family] ?? family} ${OUTCOME_WORD[last] ?? last}`;
}

/**
 * The kind, or the kind's own literal.
 *
 * The same posture as `ui/StateBadge`: a kind this shell has no reading for is
 * shown as itself through the shared `ui-state-unmapped` device, with the ignorance said out loud in the
 * tooltip. The núcleo grows kinds faster than the table does, and a plausible
 * guess would be the shell asserting a meaning it does not have.
 *
 * Exported because the drawer is the feed's second surface and must not answer
 * the same question differently. It is not a design system primitive — it knows
 * about feed kinds specifically — so it stays with the slice that owns them
 * rather than moving into `ui/`.
 *
 * **A badge does not restate its row.** The núcleo writes ids, paths and branches
 * in summaries, so the pill carries the one thing the sentence does not — the class,
 * which is also this page's filter facet (`FEED_KIND_NAMES` feeds the `kind`
 * datalist) and the only carrier of the tone that separates "went wrong" from
 * "happened". `preview/fixtures.test.ts` holds the rule as a property: no fixture
 * row's summary may equal its badge's label.
 */
export function KindBadge({ kind, short }: { kind: string; short?: boolean }) {
  const reading = readFeedKind(kind);
  if (reading !== null && short === true) {
    return (
      <Badge tone={reading.tone} title={reading.label}>
        {shortKindLabel(kind)}
      </Badge>
    );
  }
  if (reading !== null) {
    return (
      <Badge tone={reading.tone} title={kind}>
        {reading.label}
      </Badge>
    );
  }
  return (
    <Badge tone="off" className="ui-state-unmapped" title={`this shell has no reading for the feed kind "${kind}"`}>
      {kind}
    </Badge>
  );
}

/**
 * Whose line this is, and a way to see only theirs.
 *
 * A filter and not a link, because that is what the row's ids can honestly
 * carry: `project_id` narrows *this* feed through the route, while a deep
 * link would have to invent a destination — the shell has no job page at all.
 * `run_id` is the exception and it *is* a link: `/runs/{id}` exists.
 *
 * No project set is the machine acting by itself (`Global` in the núcleo:
 * `project_id IS NULL`), which is a fact worth stating rather than an empty
 * cell.
 */
function Owner({
  entry,
  onFilter,
}: {
  entry: FeedEntry;
  onFilter: (patch: Partial<FeedSearch>) => void;
}) {
  if (entry.project_id !== null) {
    return (
      <button
        type="button"
        className="feed-line-owner"
        aria-label={`Show only ${entry.project_id}`}
        onClick={() => onFilter({ project: entry.project_id ?? undefined })}
      >
        {entry.project_id}
      </button>
    );
  }
  return <span className="feed-line-owner-none">the machine itself</span>;
}

/* ------------------------------------------------------------------ errors -- */

function FeedError({ error, onRetry }: { error: unknown; onRetry: () => void }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{
          bad_request:
            `the ${DAEMON_NAME} would not accept that question: a date bound must be a full timestamp, a limit a number, and a window at most 31 days`,
          internal: `the ${DAEMON_NAME} could not read the feed: its database, not your search`,
        }}
      />
    );
  }
  return <ErrorNote onRetry={onRetry}>the {DAEMON_NAME} is not responding: nothing is known about the feed</ErrorNote>;
}

/* ----------------------------------------------------------------- helpers -- */

/** `4 h 05 min` in the list, where there is room for the unit the axis leaves off. */
function spokenSpan(ms: number): string {
  const said = span(ms);
  return /h \d\d$/.test(said) ? `${said} min` : said;
}

function ownsLine(entry: FeedEntry, project: string | undefined): boolean {
  if (project !== undefined) return entry.project_id === project;
  return true;
}

/**
 * The clock the axis's right edge and the "now" rule read, advanced every half minute.
 *
 * A poll re-renders the page every three seconds while lines arrive, but a quiet night renders
 * nothing — and a "now" rule frozen at the moment the page opened would draw the silence since as
 * not having happened yet.
 */
function useFeedNow(pulse: unknown): number {
  const tick = useNow(30_000);
  // And whenever new data lands, so a mark written a second ago is never drawn right of "now".
  return useMemo(() => Math.max(tick, Date.now()), [tick, pulse]);
}
