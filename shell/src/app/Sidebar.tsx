import { useEffect, useState, type KeyboardEvent, type ReactNode, type TransitionEvent } from "react";
import { Link, useNavigate, useRouterState } from "@tanstack/react-router";
import { PanelLeftClose } from "lucide-react";
import { NAV, SYSTEM_ITEM, type NavBadge, type NavItem } from "./nav";
import { ProjectSwitcher, typingElsewhere, type ProjectNavEntry } from "./ProjectSwitcher";
import { prefetchHandlers } from "../lib/prefetch";

export type { ProjectNavEntry };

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
export function isActive(pathname: string, path: string): boolean {
  if (path === "/") return pathname === "/";
  return pathname === path || pathname.startsWith(`${path}/`);
}

/**
 * What the item is called out loud, badge and dot included.
 *
 * `undefined` (no `aria-label`) for the ordinary case, so the visible name stays
 * the label. Only when the item carries something the ear would miss is it written out.
 */
export function spokenName(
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

export const BADGE_NOUN: Record<NavBadge, string> = {
  proposals: "waiting",
  chats: "unread",
  captures: "to answer",
};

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
