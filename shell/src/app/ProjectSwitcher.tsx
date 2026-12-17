import { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { Link, useNavigate } from "@tanstack/react-router";
import { Check, ChevronsUpDown, LayoutList, Plus, Search } from "lucide-react";
import type { AutopilotMode } from "../data/system";
import { LogoMark } from "../ui/LogoMark";
import { Quiet } from "../ui/Quiet";
import { Sheet } from "../ui/Sheet";
import { readState } from "../ui/state-map";
import mark from "../assets/brand/mark.png";
import { useIsPhone } from "../lib/useIsPhone";

// Moved out of `Sidebar.tsx` so the rail and the phone top bar share one switcher.

/** The count is `open_review_items` — pending proposals only — and the noun stays items. */
const PROJECT_BADGE_NOUN = "items to review";

/** One project, as the switcher needs it. */
export interface ProjectNavEntry {
  /** The daemon's project id, which is also the name it is known by. */
  id: string;
  mode: AutopilotMode;
  /** Decisions waiting in this project. Zero draws no count. */
  pending: number;
}

/** The project a path is inside. Three segments: `/projects/new` is the wizard. */
function projectOf(pathname: string): string | undefined {
  const parts = pathname.split("/").filter((part) => part !== "");
  return parts[0] === "projects" && parts.length >= 3 ? parts[1] : undefined;
}

/** The path a project opens at. */
function projectPath(id: string): string {
  return `/projects/${id}/state`;
}

/** A mode in words, through the app's one state table. */
function modeWord(mode: AutopilotMode): string {
  return readState("autopilot", mode)?.label ?? mode;
}

/** The chord that opens the switcher, as this machine spells it. */
const SWITCH_HINT = /mac|iphone|ipad/i.test(typeof navigator === "undefined" ? "" : navigator.platform)
  ? "⌘P"
  : "Ctrl P";

/** Whether a key press belongs to a field somebody is typing in (other than the switcher's own). */
export function typingElsewhere(target: EventTarget | null): boolean {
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
  /** Absent on the núcleo, which has no mode. */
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

/** The line shown when a typed name matches no project. */
function noMatch(query: string): string {
  const open = String.fromCharCode(0x201c);
  const close = String.fromCharCode(0x201d);
  return `No project called ${open}${query.trim()}${close}.`;
}

/**
 * The open panel, mounted only while it is open, so each opening starts with an
 * empty query and the first row highlighted.
 *
 * A combobox over a listbox: the input keeps focus, the highlighted row is
 * announced through `aria-activedescendant`, and the rows are still links.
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
  // Alphabetical: this is a list somebody scans for a name they already know.
  const matches = [...(projects ?? [])]
    .sort((a, b) => a.id.localeCompare(b.id))
    .filter((project) => project.id.toLowerCase().includes(typed));

  // The núcleo first, and only while nothing is typed: it is the way back out to Home.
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

  // Escape from anywhere in the panel, and focus goes back to the button.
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
        // Our own answer and not the router's; `exact` keeps `/` from prefix-matching every page.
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
          placeholder={"Find a project…"}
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
          {/* Nothing about projects until the daemon has answered. */}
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
          <Quiet compact says={noMatch(query)} />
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
 * has a single `Projects` row; a project is chosen here, by pointer or Ctrl+P.
 *
 * On a phone the panel opens as a bottom `Sheet` instead of hanging off the button.
 */
export function ProjectSwitcher({
  projects,
  pathname,
  collapsed,
  open,
  onOpenChange,
  onExpand,
  compact = false,
}: {
  projects: ProjectNavEntry[] | undefined;
  pathname: string;
  collapsed: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** What the button does at icon width, where it is not a switcher at all. */
  onExpand: () => void;
  /** The phone top bar's form: the phone stylesheet drops the note. */
  compact?: boolean;
}) {
  const root = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const panelId = `${useId()}-switch`;
  const phone = useIsPhone();
  const showing = open && !collapsed;

  const here = projectOf(pathname);
  const hereMode = projects?.find((project) => project.id === here)?.mode;
  const name = here ?? "NucleOS";
  // The mode in words where the menu only draws a dot — the button is the workspace's own line.
  const modeNote = here === undefined ? undefined : hereMode === undefined ? "project" : modeWord(hereMode);
  const count =
    projects === undefined ? undefined : `${projects.length} ${projects.length === 1 ? "project" : "projects"}`;
  const note = [modeNote, count].filter((part): part is string => part !== undefined).join(" · ");

  // Closing on a press anywhere else, without a full-screen invisible overlay. The phone sheet closes itself.
  useEffect(() => {
    if (!showing || phone) return;

    function onPointerDown(event: PointerEvent) {
      if (root.current?.contains(event.target as Node) === true) return;
      onOpenChange(false);
    }

    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [showing, phone, onOpenChange]);

  function close(refocus: boolean) {
    onOpenChange(false);
    if (refocus) button.current?.focus();
  }

  return (
    <div className={compact ? "nav-switch nav-switch-compact" : "nav-switch"} ref={root}>
      <button
        ref={button}
        type="button"
        className="nav-switch-button"
        // Collapsed it is not a disclosure at all: no `aria-expanded`, no `aria-controls`.
        aria-expanded={collapsed ? undefined : showing}
        aria-controls={collapsed || !showing ? undefined : panelId}
        // Spelled out so the name does not run into the note.
        aria-label={collapsed ? "Expand the sidebar" : `${name}: switch project`}
        title={collapsed ? "Expand the sidebar" : undefined}
        onClick={collapsed ? onExpand : () => onOpenChange(!showing)}
      >
        {/* The lead box: the mark on the núcleo, the project's initial inside one. */}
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
          <span className={here === undefined ? "nav-switch-name nav-switch-wordmark" : "nav-switch-name"}>
            {here === undefined ? (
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

      {showing && !phone ? <SwitcherPanel id={panelId} projects={projects} here={here} onClose={close} /> : null}
      {phone ? (
        <Sheet open={showing} onOpenChange={onOpenChange} title="Projects">
          <SwitcherPanel id={panelId} projects={projects} here={here} onClose={close} />
        </Sheet>
      ) : null}
    </div>
  );
}
