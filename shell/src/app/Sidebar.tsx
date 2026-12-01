import { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode, type TransitionEvent } from "react";
import { Link, useNavigate, useRouterState } from "@tanstack/react-router";
import { Check, ChevronsUpDown, LayoutList, PanelLeftClose, Plus, Search } from "lucide-react";
import { NAV, SYSTEM_ITEM, type NavBadge, type NavItem } from "./nav";
import type { AutopilotMode } from "../data/system";
import { LogoMark } from "../ui/LogoMark";
import { Quiet } from "../ui/Quiet";
import { readState } from "../ui/state-map";
import mark from "../assets/brand/mark.png";
import { prefetchHandlers } from "../lib/prefetch";

/**
 * Where the icon-collapse lives between sessions: `localStorage`, not the núcleo.
 * It is per window, and a daemon round trip would flicker the rail open on cold start.
 */
const COLLAPSE_KEY = "nucleos.sidebar.collapsed";

/**
 * Reading and writing never throw: a storage that refuses (locked profile,
 * storage disabled) means the sidebar opens wide, not that the app fails to render.
 */
function readCollapsed(): boolean {
  try {
    return window.localStorage.getItem(COLLAPSE_KEY) === "1";
  } catch {
    return false;
  }
}

function writeCollapsed(collapsed: boolean): void {
  try {
    window.localStorage.setItem(COLLAPSE_KEY, collapsed ? "1" : "0");
  } catch {
    // See above: a preference that cannot be saved is not an error worth showing.
  }
}

/**
 * Is this item the page you are on?
 *
 * Prefix-matching on the segment boundary, so `/runs/412` keeps Runs lit (equality
 * would leave the rail dark on detail routes). `/` is exempt: a prefix rule would
 * light Home everywhere. `Projects` stays lit anywhere under `/projects/...`.
 */
function isActive(pathname: string, path: string): boolean {
  if (path === "/") return pathname === "/";
  return pathname === path || pathname.startsWith(`${path}/`);
}

/**
 * What the item is called out loud, badge and dot included.
 *
 * `undefined` (no `aria-label`) for the ordinary case, so the visible name stays
 * the label. Only when the item carries something the ear would miss is it written out.
 */
function spokenName(
  label: string,
  count: number | undefined,
  noun: string,
  alert: boolean,
): string | undefined {
  const extras: string[] = [];
  if (count !== undefined) extras.push(`${count} ${noun}`);
  if (alert) extras.push("needs attention");
  return extras.length === 0 ? undefined : `${label}, ${extras.join(", ")}`;
}

const BADGE_NOUN: Record<NavBadge, string> = {
  proposals: "waiting",
  chats: "unread",
  captures: "to answer",
};
// The count is `open_review_items` — pending proposals only — and the noun stays items.
const PROJECT_BADGE_NOUN = "items to review";

/**
 * One project, as the switcher needs it.
 *
 * Deliberately not `ProjectSummary`: that would tie the sidebar to the roster
 * route's shape. What is here is what is drawn.
 */
export interface ProjectNavEntry {
  /** The daemon's project id, which is also the name it is known by. */
  id: string;
  mode: AutopilotMode;
  /** Decisions waiting in this project. Zero draws no count — a count is a summons. */
  pending: number;
}

/**
 * The project a path is inside, so the switcher names it across all its modes.
 *
 * Three segments and not two: `/projects/new` is the wizard, and a project that
 * happened to be called `new` lives at `/projects/new/state`.
 */
function projectOf(pathname: string): string | undefined {
  const parts = pathname.split("/").filter((part) => part !== "");
  return parts[0] === "projects" && parts.length >= 3 ? parts[1] : undefined;
}

/* --------------------------------------------------------------- switcher -- */

/** The path a project opens at — Estado, the mode that answers the arrival question. */
function projectPath(id: string): string {
  return `/projects/${id}/state`;
}

/** A mode in words, through the app's one state table rather than a second spelling of it. */
function modeWord(mode: AutopilotMode): string {
  return readState("autopilot", mode)?.label ?? mode;
}

/**
 * The chord that opens the switcher, as this machine spells it — the same test
 * the palette's `shortcutHint` makes for its own chord.
 */
const SWITCH_HINT = /mac|iphone|ipad/i.test(typeof navigator === "undefined" ? "" : navigator.platform)
  ? "⌘P"
  : "Ctrl P";

/**
 * Whether a key press belongs to a field somebody is typing in.
 *
 * Ctrl+P is the browser's Print, so the switcher takes it everywhere except from
 * a field that is not its own, where an editor may have a meaning for it.
 */
function typingElsewhere(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.closest(".nav-switch") !== null) return false;
  return (
    target.isContentEditable ||
    target.matches("input, textarea, select") ||
    target.closest('[contenteditable=""], [contenteditable="true"]') !== null
  );
}

/** One row of the list: the núcleo, or a project. */
interface SwitchOption {
  key: string;
  label: string;
  path: string;
  /** Absent on the núcleo, which has no mode and draws the mark instead of a dot. */
  mode?: AutopilotMode;
  pending: number;
  current: boolean;
}

/** The name with the typed text marked — first match, case-insensitive. */
function withMatch(name: string, query: string): ReactNode {
  if (query === "") return name;
  const at = name.toLowerCase().indexOf(query);
  if (at < 0) return name;
  return (
    <>
      {name.slice(0, at)}
      <mark>{name.slice(at, at + query.length)}</mark>
      {name.slice(at + query.length)}
    </>
  );
}

/**
 * The open panel, mounted only while it is open.
 *
 * Mounting fresh resets it: every opening starts with an empty query and the
 * first row highlighted.
 *
 * A combobox over a listbox, not a `role="menu"`: the input keeps focus, the
 * highlighted row is announced through `aria-activedescendant`, and the rows are
 * still links. Hover and arrow keys move ONE highlight, or Enter is ambiguous.
 */
function SwitcherPanel({
  id,
  projects,
  here,
  onClose,
}: {
  id: string;
  projects: ProjectNavEntry[] | undefined;
  here: string | undefined;
  /** `refocus` hands focus back to the button — Escape does, a navigation does not. */
  onClose: (refocus: boolean) => void;
}) {
  const [query, setQuery] = useState("");
  const [hot, setHot] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  const navigate = useNavigate();
  const base = useId();
  const listId = `${base}-list`;
  const labelId = `${base}-label`;

  useEffect(() => {
    input.current?.focus();
  }, []);

  const typed = query.trim().toLowerCase();
  /*
    Alphabetical, not the daemon's order: this is a list somebody scans for a
    name they already know, and the daemon's order is a fact about its storage.
  */
  const matches = [...(projects ?? [])]
    .sort((a, b) => a.id.localeCompare(b.id))
    .filter((project) => project.id.toLowerCase().includes(typed));

  /*
    The núcleo first, and only while nothing is typed: it is the way back out to
    Home, not a project, and a query is a search among projects.
  */
  const options: SwitchOption[] = [
    ...(typed === ""
      ? [{ key: "nucleos", label: "NucleOS", path: "/", pending: 0, current: here === undefined }]
      : []),
    ...matches.map((project) => ({
      key: `project:${project.id}`,
      label: project.id,
      path: projectPath(project.id),
      mode: project.mode,
      pending: project.pending,
      current: project.id === here,
    })),
  ];

  const active = options.length === 0 ? -1 : Math.min(hot, options.length - 1);
  const optionId = (index: number) => `${base}-option-${index}`;

  useEffect(() => {
    if (active < 0) return;
    document.getElementById(`${base}-option-${active}`)?.scrollIntoView({ block: "nearest" });
  }, [active, base]);

  function onInputKey(event: KeyboardEvent<HTMLInputElement>) {
    const count = options.length;
    let next: number | undefined;
    if (event.key === "ArrowDown") next = count === 0 ? undefined : (active + 1) % count;
    else if (event.key === "ArrowUp") next = count === 0 ? undefined : (active - 1 + count) % count;
    else if (event.key === "Home") next = count === 0 ? undefined : 0;
    else if (event.key === "End") next = count === 0 ? undefined : count - 1;
    else if (event.key === "Enter") {
      event.preventDefault();
      if (active < 0) return;
      void navigate({ to: options[active].path });
      onClose(false);
      return;
    } else return;

    event.preventDefault();
    if (next !== undefined) setHot(next);
  }

  /*
    Escape from anywhere in the panel — the input or a footer link reached by
    Tab — and focus goes back to the button. A panel that closes and drops focus
    on `document.body` leaves a keyboard reader at the top of the page.
  */
  function onPanelKey(event: KeyboardEvent<HTMLDivElement>) {
    if (event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    onClose(true);
  }

  function option(entry: SwitchOption, index: number) {
    const extras: string[] = [];
    if (entry.mode !== undefined) extras.push(modeWord(entry.mode));
    if (entry.pending > 0) extras.push(`${entry.pending} ${PROJECT_BADGE_NOUN}`);
    return (
      <Link
        key={entry.key}
        id={optionId(index)}
        to={entry.path}
        role="option"
        aria-selected={index === active}
        /*
          Our own answer and not the router's: from `/projects/alpha/workflows`
          the row points at `/state`, which the router does not consider current,
          and the switcher does. `exact` keeps the router from adding a second
          opinion — `/` would otherwise prefix-match every page there is.
        */
        aria-current={entry.current ? "page" : undefined}
        activeOptions={{ exact: true }}
        // The mode is a dot and the count a bare number on screen; both are words here.
        aria-label={extras.length === 0 ? undefined : `${entry.label}, ${extras.join(", ")}`}
        title={entry.mode === undefined ? undefined : modeWord(entry.mode)}
        // Out of the tab order: the input owns focus, and these are reached by arrow.
        tabIndex={-1}
        className={index === active ? "nav-switch-item nav-switch-hot" : "nav-switch-item"}
        onPointerMove={() => {
          if (index !== active) setHot(index);
        }}
        onClick={() => onClose(false)}
      >
        <span className="nav-switch-slot">
          {entry.mode === undefined ? (
            <img className="nav-switch-mini" src={mark} alt="" />
          ) : (
            <span className="nav-switch-dot" data-mode={entry.mode} aria-hidden="true" />
          )}
        </span>
        <span className="nav-switch-label">{withMatch(entry.label, typed)}</span>
        {entry.pending > 0 ? (
          <span className="nav-switch-count" aria-hidden="true">
            {entry.pending}
          </span>
        ) : null}
        {entry.current ? <Check className="nav-switch-tick" strokeWidth={2} aria-hidden="true" /> : null}
      </Link>
    );
  }

  const nucleo = typed === "" ? options[0] : undefined;
  const offset = nucleo === undefined ? 0 : 1;

  return (
    <div className="nav-switch-menu" id={id} onKeyDown={onPanelKey}>
      <div className="nav-switch-search">
        <Search className="nav-switch-search-icon" strokeWidth={1.5} aria-hidden="true" />
        <input
          ref={input}
          type="text"
          className="nav-switch-input"
          role="combobox"
          aria-label="Find a project"
          aria-expanded="true"
          aria-controls={listId}
          aria-autocomplete="list"
          aria-activedescendant={active < 0 ? undefined : optionId(active)}
          placeholder="Find a project…"
          autoComplete="off"
          spellCheck={false}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setHot(0);
          }}
          onKeyDown={onInputKey}
        />
        <kbd className="nav-switch-kbd" aria-hidden="true">
          {SWITCH_HINT}
        </kbd>
      </div>

      <div className="nav-switch-scroll">
        <div role="listbox" id={listId} aria-label="Switch to">
          {nucleo === undefined ? null : option(nucleo, 0)}
          {/*
            Nothing about projects until the daemon has answered: no count and no
            "no projects" line, because `undefined` is "it has not spoken", and a
            sentence about what it did not say is a claim nobody measured.
          */}
          {projects === undefined ? null : (
            <div role="group" aria-labelledby={labelId}>
              <div className="nav-switch-section" id={labelId}>
                <span>Projects</span>
                <span className="nav-switch-total">{matches.length}</span>
              </div>
              {options.slice(offset).map((entry, index) => option(entry, index + offset))}
            </div>
          )}
        </div>
        {projects !== undefined && typed !== "" && matches.length === 0 ? (
          <Quiet compact says={`No project called “${query.trim()}”.`} />
        ) : null}
      </div>

      <div className="nav-switch-foot">
        <Link to="/projects" className="nav-switch-item" activeOptions={{ exact: true }} onClick={() => onClose(false)}>
          <LayoutList className="nav-switch-foot-icon" strokeWidth={1.5} aria-hidden="true" />
          <span className="nav-switch-label">All projects</span>
        </Link>
        <Link to="/projects/new" className="nav-switch-item" onClick={() => onClose(false)}>
          <Plus className="nav-switch-foot-icon" strokeWidth={1.5} aria-hidden="true" />
          <span className="nav-switch-label">New project</span>
        </Link>
      </div>
    </div>
  );
}

/**
 * The project switcher: the one list of projects in the app's chrome. The rail
 * has a single `Projects` row (a daemon-sized roster in the nav pushed other
 * destinations off the bottom); a project is chosen here, by pointer or Ctrl+P.
 */
function ProjectSwitcher({
  projects,
  pathname,
  collapsed,
  open,
  onOpenChange,
  onExpand,
}: {
  projects: ProjectNavEntry[] | undefined;
  pathname: string;
  collapsed: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /**
   * What the button does at icon width, where it is not a switcher at all.
   *
   * A 56px rail has no room for a panel, so the button becomes the way back out.
   * Ctrl+P still works there: it expands the rail first.
   */
  onExpand: () => void;
}) {
  const root = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const panelId = `${useId()}-switch`;
  const showing = open && !collapsed;

  const here = projectOf(pathname);
  const hereMode = projects?.find((project) => project.id === here)?.mode;
  const name = here ?? "NucleOS";
  // The mode in words where the menu only draws a dot — the button is the workspace's own line.
  const modeNote = here === undefined ? undefined : hereMode === undefined ? "project" : modeWord(hereMode);
  const count =
    projects === undefined ? undefined : `${projects.length} ${projects.length === 1 ? "project" : "projects"}`;
  const note = [modeNote, count].filter((part): part is string => part !== undefined).join(" · ");

  /*
    Closing on a press anywhere else, without a full-screen invisible overlay.
    That overlay swallows the first click on whatever you were actually reaching
    for, and it is invisible to the keyboard.
  */
  useEffect(() => {
    if (!showing) return;

    function onPointerDown(event: PointerEvent) {
      if (root.current?.contains(event.target as Node) === true) return;
      onOpenChange(false);
    }

    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [showing, onOpenChange]);

  function close(refocus: boolean) {
    onOpenChange(false);
    if (refocus) button.current?.focus();
  }

  return (
    <div className="nav-switch" ref={root}>
      <button
        ref={button}
        type="button"
        className="nav-switch-button"
        /*
          Two controls in one box, and the attributes say which one it currently
          is. Collapsed it is not a disclosure at all, so it carries no
          `aria-expanded` and no `aria-controls` — claiming to own a panel that
          cannot open is worse than claiming nothing.
        */
        aria-expanded={collapsed ? undefined : showing}
        aria-controls={collapsed || !showing ? undefined : panelId}
        /*
          Spelled out rather than left to the button's text, which would run the
          name into the note ("NucleOS the núcleo"). Collapsed there is no text at
          all, and a button whose whole content is an `alt=""` image has no name.
        */
        aria-label={collapsed ? "Expand the sidebar" : `${name}: switch project`}
        title={collapsed ? "Expand the sidebar" : undefined}
        onClick={collapsed ? onExpand : () => onOpenChange(!showing)}
      >
        {/*
          The lead box: the mark on the núcleo, the project's initial inside one.
          The mark is the one place in the rail the brand appears, and `--accent`
          is never spent on state — so the mode inside a project is a dot in the
          corner, on its own tone, and never a cyan anything.
        */}
        <span className="nav-switch-lead">
          {here === undefined ? (
            <LogoMark mode="static" size={24} label="" className="nav-switch-mark" />
          ) : (
            <>
              <span className="nav-switch-initial">{here.charAt(0).toUpperCase()}</span>
              {hereMode === undefined ? null : (
                <span className="nav-switch-dot nav-switch-corner" data-mode={hereMode} />
              )}
            </>
          )}
        </span>
        <span className="nav-switch-text">
          <span className={here === undefined ? "nav-switch-name nav-switch-wordmark" : "nav-switch-name"}>{here === undefined ? (
              <>
                Nucle<span className="nav-switch-wordmark-os">OS</span>
              </>
            ) : (
              name
            )}
          </span>
          {note === "" ? null : <span className="nav-switch-note">{note}</span>}
        </span>
        <span className="nav-switch-cbox">
          <ChevronsUpDown className="nav-switch-chevron" strokeWidth={1.5} aria-hidden="true" />
        </span>
      </button>

      {showing ? <SwitcherPanel id={panelId} projects={projects} here={here} onClose={close} /> : null}
    </div>
  );
}

/* ------------------------------------------------------------------ rail -- */

export interface SidebarProps {
  /**
   * Counts for the items that carry one, by badge source.
   *
   * A count the shell has no source for yet is simply absent, and an absent
   * count renders no badge — which is honest. A zero renders no badge either,
   * for a different reason: a badge is a summons, and "0 waiting" summons
   * nobody while still taking the eye.
   */
  badges?: Partial<Record<NavBadge, number>>;
  /** `?item=` value of the most urgent open capture request; the Brain row opens it when it has a count. */
  urgentCapture?: string;
  /**
   * The project roster, for the switcher — the one list of projects.
   *
   * Passed in, not fetched: the rail needs only a router, so it tests without a
   * daemon. `undefined` (roster not answered) offers the núcleo and footer and
   * says nothing about how many projects exist.
   */
  projects?: ProjectNavEntry[];
  /**
   * Something in the machine wants looking at; System gets a dot.
   *
   * A boolean: `AppShell` reads the daemon's subsystem aggregate and decides what
   * counts as trouble; the rail only draws the dot.
   */
  systemAlert?: boolean;
  /**
   * The control that shares System's row — the notifications drawer, today.
   *
   * A slot because the drawer needs live queries. Both halves of the row are
   * marks only, with the word in the accessible name and the title.
   */
  besideSystem?: ReactNode;
  /**
   * The pinned footer — connection line, budget, kill switch.
   *
   * Passed in so this stays a navigation component (router only, testable without
   * a daemon) and the pinning lives in one layout rule.
   */
  children?: ReactNode;
}

/**
 * The left rail: every page in the app, and the state of the machine under it.
 *
 * The switcher, then three groups, then a pinned footer. The pinning is the
 * load-bearing part: the kill switch has to be reachable without scrolling, from
 * every page, at any scroll position of the item list — so the scrolling region
 * is the groups alone and the footer is its sibling, not its last child.
 *
 * Drawing follows the `dashboard-sidebar` paste, except three deliberate
 * departures:
 *
 *  - **The hidden scrollbar** stays visible: hiding it left eight destinations
 *    unreachable with no sign they existed. The fade at the cut stays too.
 *  - **The neutral active fill** (`bg-black/5`, same as hover) is not used: in
 *    light mode current and hovered rows would be indistinguishable. The accent
 *    bar stays.
 *  - **The shortcut chips and the Search row** are not drawn: the palette is
 *    per-page, not rail-level, so they would be invented affordances.
 */
export function Sidebar({ badges, urgentCapture, projects, systemAlert, besideSystem, children }: SidebarProps) {
  const [collapsed, setCollapsed] = useState(readCollapsed);
  /**
   * What is *drawn* at icon width, as opposed to what the rail is currently wide.
   *
   * The two differ only for the 240ms the rail spends closing: `collapsed` flips
   * on the click, `iconsOnly` waits for the slide to finish so labels are clipped
   * by the narrowing rail, not switched off while it is still wide. Opening does
   * not wait. Both start from storage, so a rail that opens shut has no lag.
   */
  const [iconsOnly, setIconsOnly] = useState(readCollapsed);
  const [switcherOpen, setSwitcherOpen] = useState(false);
  const pathname = useRouterState({ select: (state) => state.location.pathname });
  const navigate = useNavigate();

  function toggleCollapsed() {
    const next = !collapsed;
    setCollapsed(next);
    writeCollapsed(next);
    if (next) setSwitcherOpen(false);
    else setIconsOnly(false);
  }

  /**
   * Ctrl+P (Cmd+P) opens the switcher from anywhere in the window.
   *
   * `preventDefault` is required: unhandled, the chord is Print. A collapsed rail
   * is expanded first (the panel hangs off the open rail's button) and the
   * icons-only layout comes off on the same render. `defaultPrevented` lets
   * anything that already answered the chord keep it, like the palette's Ctrl+K.
   */
  useEffect(() => {
    function onKey(event: globalThis.KeyboardEvent) {
      if (event.defaultPrevented) return;
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.shiftKey) return;
      if (event.key.toLowerCase() !== "p" || typingElsewhere(event.target)) return;
      event.preventDefault();
      if (collapsed) {
        setCollapsed(false);
        writeCollapsed(false);
        setIconsOnly(false);
      }
      setSwitcherOpen(true);
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [collapsed]);

  /**
   * The end of the slide, which is when the icons-only layout is allowed in.
   *
   * Read from the event, not timed against the CSS, so they cannot drift apart
   * (reduced motion cuts the duration to 0.01ms in `base.css`). Both guards
   * matter: inner transitions (row hover colour) bubble here, and only `width`
   * ending means the rail has arrived.
   */
  function onSlideEnd(event: TransitionEvent<HTMLElement>) {
    if (event.target !== event.currentTarget || event.propertyName !== "width") return;
    setIconsOnly(collapsed);
  }

  /**
   * The net under `transitionend`, for the places where transitions do not run.
   *
   * A transition that never starts never ends, leaving a 56px rail wearing its
   * open layout (labels clipped to nothing). jsdom and zero durations do exactly
   * that. Longer than the slide on purpose: a fallback, cleared unfired when the
   * event already set the state.
   */
  useEffect(() => {
    if (collapsed === iconsOnly) return;
    const timer = setTimeout(() => setIconsOnly(collapsed), 400);
    return () => clearTimeout(timer);
  }, [collapsed, iconsOnly]);

  /**
   * Keyboard handling for the whole rail, in one place.
   *
   * Arrow keys walk and wrap; Home/End jump. Enter navigates itself instead of
   * leaving it to the anchor default, or the router would see it twice.
   *
   * Scoped to `[data-nav-path]`, which the switcher's links deliberately lack: an
   * open menu has its own arrows, and focus must not walk into the rail behind it.
   */
  function handleKeyDown(event: KeyboardEvent<HTMLElement>) {
    const focused = (event.target as HTMLElement).closest<HTMLElement>("[data-nav-path]");

    if (event.key === "Enter") {
      const path = focused?.dataset.navPath;
      if (path === undefined) return;
      event.preventDefault();
      void navigate({ to: path });
      return;
    }

    if (event.key !== "ArrowDown" && event.key !== "ArrowUp" && event.key !== "Home" && event.key !== "End") {
      return;
    }

    const items = Array.from(event.currentTarget.querySelectorAll<HTMLElement>("[data-nav-path]"));
    if (items.length === 0 || focused === null) return;
    const current = items.indexOf(focused);
    if (current < 0) return;

    let next: number;
    if (event.key === "Home") next = 0;
    else if (event.key === "End") next = items.length - 1;
    else if (event.key === "ArrowDown") next = (current + 1) % items.length;
    else next = (current - 1 + items.length) % items.length;

    event.preventDefault();
    items[next].focus();
  }

  /** One row. */
  function item(entry: NavItem, options: { alert?: boolean; markOnly?: boolean } = {}) {
    const { alert = false, markOnly = false } = options;
    const active = isActive(pathname, entry.path);
    const count = entry.badge === undefined ? undefined : badges?.[entry.badge];
    const noun = entry.badge === undefined ? "" : BADGE_NOUN[entry.badge];
    const counted = count !== undefined && count > 0;
    const classes = ["nav-item"];
    if (active) classes.push("nav-item-active");

    const Icon = entry.icon;

    return (
      <Link
        to={entry.path}
        // The Brain's counter leads to the open request that expires first, not to the page's top.
        search={
          entry.badge === "captures" && counted && urgentCapture !== undefined
            ? ({ item: urgentCapture } as never)
            : undefined
        }
        data-nav-path={entry.path}
        {...prefetchHandlers(entry.path)}
        className={classes.join(" ")}
        aria-current={active ? "page" : undefined}
        /*
          Spelled out rather than left to the name computation over the
          children, which concatenates adjacent inline text with no separator
          and would announce this item as "Waiting7". A count that is on screen
          and not in the accessible name is a summons only some people get.
        */
        aria-label={spokenName(entry.label, counted ? count : undefined, noun, alert)}
        title={iconsOnly || markOnly ? entry.label : undefined}
      >
        <Icon className="nav-icon" strokeWidth={1.7} aria-hidden="true" />
        <span className="nav-label">{entry.label}</span>
        {counted ? (
          <span className="nav-badge" aria-hidden="true">
            {count}
          </span>
        ) : null}
        {alert ? <span className="nav-dot" aria-hidden="true" /> : null}
      </Link>
    );
  }

  return (
    <nav
      /*
        Two classes and not one: `nav-narrow` is the width, `nav-collapsed` is
        the icons-only drawing, and they disagree for the length of the slide.
        See `iconsOnly` above.
      */
      className={["nav", collapsed ? "nav-narrow" : null, iconsOnly ? "nav-collapsed" : null]
        .filter((name) => name !== null)
        .join(" ")}
      aria-label="Sections"
      onKeyDown={handleKeyDown}
      onTransitionEnd={onSlideEnd}
    >
      <div className="nav-brand">
        <ProjectSwitcher
          projects={projects}
          pathname={pathname}
          collapsed={iconsOnly}
          open={switcherOpen}
          onOpenChange={setSwitcherOpen}
          onExpand={toggleCollapsed}
        />
        {/*
          Only on the way in, and that is the whole of the change: collapsed, the
          mark above is the way back out, so a second arrow beside it would be a
          duplicate control in the one place with no room for it — and the row
          keeps exactly the height it had, which is what stops the rail's rows
          from shifting under the pointer when the state changes.

          A raw button rather than the `Button` primitive: this is chrome for the
          rail itself, sized to the rail, and `Button` deliberately refuses a
          className so that nothing can quietly grow a fourteenth variant.

          No `aria-pressed`. This is no longer one toggle in two states but two
          controls, each of which does one thing, and a pressed state on a button
          that disappears when pressed says nothing anybody can use.
        */}
        {iconsOnly ? null : (
          <button
            type="button"
            className="nav-collapse"
            onClick={toggleCollapsed}
            aria-label="Collapse the sidebar to icons"
            title="Collapse the sidebar to icons"
          >
            <PanelLeftClose className="nav-collapse-icon" strokeWidth={1.5} aria-hidden="true" />
          </button>
        )}
      </div>

      <div className="nav-scroll">
        {NAV.map((group) => (
          <div className="nav-group" key={group.id}>
            <h2 className="nav-group-label" id={`nav-group-${group.id}`}>
              {group.label}
            </h2>
            <ul className="nav-list" aria-labelledby={`nav-group-${group.id}`}>
              {group.items.map((entry) => (
                <li key={entry.id}>{item(entry)}</li>
              ))}
            </ul>
          </div>
        ))}
      </div>

      <div className="nav-footer">
        {/*
          System and the drawer split one row, marks only (owner's call,
          2026-10-05): two places you go when told to, not two rows of the rail.
        */}
        <div className="nav-footer-pair">
          {item(SYSTEM_ITEM, { alert: systemAlert === true, markOnly: true })}
          {besideSystem}
        </div>
        {/*
          The divider lives in the slot: the break that matters is between the
          things you read and the control that stops the machine, and only the
          slot's filler knows where it falls.
        */}
        {children}
      </div>
    </nav>
  );
}
