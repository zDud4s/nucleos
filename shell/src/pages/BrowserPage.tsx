// §spec pilar-de-browser
import { useCallback, useEffect, useRef, useState, type FormEvent, type KeyboardEvent, type MouseEvent, type ReactNode } from "react";
import { ArrowLeft, ArrowRight, Bot, Lock, LockOpen, Plus, RotateCw, Square, X } from "lucide-react";
import { useProjects } from "../data/system";
import {
  EMPTY_PROJECT_TABS as EMPTY,
  findTabBySessionId,
  NO_PROJECT,
  tabBack,
  tabClose,
  tabForward,
  tabNavigate,
  tabReload,
  tabStop,
  tabsShow,
  type Bounds,
  type Tab,
} from "../data/browser-tabs";
import { reportAgentTabClosed } from "../data/browser-agent";
import {
  consumeFocus,
  getBrowserState,
  openOwnerTab,
  patchTab,
  ensureProjectAgent,
  setActiveTab,
  setBoundsProvider,
  setTabMap,
  unmarkCreated,
  useBrowserStore,
} from "../data/browser-store";
import { AgentControlBar, useHumanDriving } from "./AgentControlBar";
import { OwnerAgentBar } from "./OwnerAgentBar";
import { TabBindingPicker } from "./TabBindingPicker";
import { isBound, isDriving, useOwnerTabs } from "../data/browser-owner-agent";
import { Button, ErrorNote, IconButton, Select, StateView, toastManager } from "../ui";
import { useOverlayOpen } from "../ui/overlay";
import { resolveOmnibox } from "./browser-omnibox";
import { isEditableTarget } from "../lib/useHistoryNavigation";
import "./browser-page.css";

const NO_BOUNDS: Bounds = { x: 0, y: 0, width: 0, height: 0 };

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * The integrated browser: a tab strip and toolbar in React, and a placeholder that the native
 * WebView2 child window is laid over. Tabs are kept per scope (a project, or "No project"); the
 * native webviews survive
 * leaving the page, they are only hidden. `actions` (the page's panel toggles) close the address
 * row, so the browser's own bars are the only chrome the page has.
 */
export function BrowserPage({ actions }: { actions?: ReactNode } = {}) {
  const projectList = useProjects().data;
  const projects = projectList ?? [];
  const overlayOpen = useOverlayOpen();
  const [picked, setPicked] = useState<string | null>(null);
  // A scope key: a project id, or NO_PROJECT ("No project", always offered). Never null.
  const project = picked ?? projects[0]?.project_id ?? NO_PROJECT;

  const { tabMap, created, focusIntent, agentNotice, runtimeMissing } = useBrowserStore();
  // The agent browser being down is a passing fact, not page content: it surfaces as a toast, once per
  // project and reason, and the owner's own tabs carry on.
  const agentUnavailable = agentNotice[project];
  useEffect(() => {
    if (agentUnavailable === undefined) return;
    toastManager.add({
      title: "Agent browser unavailable",
      description: `${agentUnavailable}. Your own tabs still work.`,
      dedupeKey: `agent-browser:${project}:${agentUnavailable}`,
    });
  }, [project, agentUnavailable]);
  const [highlightControl, setHighlightControl] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [draft, setDraft] = useState("");

  const placeholder = useRef<HTMLDivElement | null>(null);
  const lastBounds = useRef<Bounds>(NO_BOUNDS);

  const current = tabMap[project] ?? EMPTY;
  const active = current.tabs.find((tab) => tab.id === current.activeId) ?? null;
  // `created` (from the store) holds the tabs whose native webview exists; a tab is only shown
  // once its creation has resolved.
  const activeReady = active !== null && created.has(active.id);
  const shownId = overlayOpen || runtimeMissing || !activeReady ? null : (active?.id ?? null);
  const tabCount = current.tabs.length;
  const failedActive = active?.failed ?? false;
  // An agent tab belongs to the agent until the person presses [Take control]; a detached one
  // (no session id, e.g. after a process failure) never becomes drivable again.
  const humanDriving = useHumanDriving(active?.sessionId);
  // An owner tab the agent drives (leased/busy) is locked too; the state is the daemon's row.
  const { rowOf, rows: ownerRows } = useOwnerTabs();
  const activeRow = active === null || active.role === "agent" ? undefined : rowOf(active.id);
  const ownerDriven = isDriving(activeRow);
  const agentLocked = (active?.role === "agent" && !humanDriving) || ownerDriven;

  const readBounds = useCallback((): Bounds => {
    const el = placeholder.current;
    if (el !== null) {
      const rect = el.getBoundingClientRect();
      lastBounds.current = { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
    }
    return lastBounds.current;
  }, []);

  // Tell the store where the native webview goes, so agent tabs opened while this page is not
  // mounted are created with real bounds once it is.
  useEffect(() => {
    setBoundsProvider(readBounds);
    return () => setBoundsProvider(null);
  }, [readBounds]);

  // An agent focus request: switch to its project and tab, and draw the eye to the control bar.
  useEffect(() => {
    if (focusIntent === null) return;
    const found = findTabBySessionId(getBrowserState().tabMap, focusIntent.sessionId);
    if (found !== undefined) {
      setPicked(focusIntent.project);
      const tabId = found.tab.id;
      setTabMap((map) => {
        const entry = map[focusIntent.project];
        if (entry === undefined || entry.activeId === tabId) return map;
        return { ...map, [focusIntent.project]: { ...entry, activeId: tabId } };
      });
      setHighlightControl(true);
    }
    consumeFocus();
  }, [focusIntent]);

  useEffect(() => {
    if (!highlightControl) return;
    const timer = setTimeout(() => setHighlightControl(false), 3000);
    return () => clearTimeout(timer);
  }, [highlightControl]);

  const guard = useCallback((work: Promise<unknown>) => {
    work.then(
      () => setError(null),
      (e: unknown) => setError(message(e)),
    );
  }, []);

  // Keep the native webview over the placeholder, and hide everything while an overlay is open.
  useEffect(() => {
    const sync = () => {
      const bounds = readBounds();
      // A collapsed placeholder has nothing to lay a webview over: hide instead.
      const usable = bounds.width > 0 && bounds.height > 0;
      guard(tabsShow(usable ? shownId : null, bounds));
    };
    sync();
    const el = placeholder.current;
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(sync);
    if (el !== null) observer?.observe(el);
    window.addEventListener("resize", sync);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", sync);
    };
    // error / failedActive / tabCount shift the placeholder without resizing it, which the
    // ResizeObserver does not see, so they re-run the sync.
  }, [shownId, runtimeMissing, error, failedActive, tabCount, readBounds, guard]);

  // Leaving the page hides the webviews; they stay alive.
  useEffect(
    () => () => {
      void tabsShow(null, lastBounds.current).catch(() => {});
    },
    [],
  );

  // Publish the scope and tab in front: the Agent panel reads them from the store, never from here.
  useEffect(() => {
    setActiveTab({ scope: project, tab: active });
  }, [project, active]);

  // Show the address of the tab in front.
  useEffect(() => {
    setDraft(active?.url ?? "");
  }, [active?.id, active?.url]);

  // The `browser://` listeners live in the store's bridge, so they run on every route.
  const openTab = useCallback((projectId: string, url: string) => {
    openOwnerTab(projectId, url).catch((e: unknown) => setError(message(e)));
  }, []);

  // Prepare the agent browser environment once per scope; never blocks the owner's tabs. While the
  // project list is still loading the default scope is provisional, so nothing is prepared yet.
  const ensured = useRef<Set<string>>(new Set());
  const scopeSettled = picked !== null || projectList !== undefined;
  useEffect(() => {
    if (!scopeSettled || ensured.current.has(project)) return;
    ensured.current.add(project);
    const target = project;
    void ensureProjectAgent(target);
  }, [project, scopeSettled]);

  function switchProject(next: string) {
    guard(tabsShow(null, readBounds()));
    setPicked(next);
  }

  function activate(id: string) {
    setTabMap((map) => ({ ...map, [project]: { ...(map[project] ?? EMPTY), activeId: id } }));
  }

  function closeTab(id: string) {
    const closing = current.tabs.find((tab) => tab.id === id);
    const index = current.tabs.findIndex((tab) => tab.id === id);
    const tabs = current.tabs.filter((tab) => tab.id !== id);
    const activeId =
      current.activeId === id ? (tabs[Math.min(index, tabs.length - 1)]?.id ?? null) : current.activeId;
    setTabMap((map) => ({ ...map, [project]: { tabs, activeId } }));
    unmarkCreated(id);
    guard(tabClose(id));
    if (closing?.role === "agent" && closing.sessionId !== undefined) {
      void reportAgentTabClosed(closing.sessionId);
    }
  }

  function openInMyTabs(tab: Tab) {
    const url = tab.url === "" || tab.url.startsWith("about:blank") ? "about:blank" : tab.url;
    openTab(project, url);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (active === null) return;
    const url = resolveOmnibox(draft);
    if (url === null) return;
    guard(tabNavigate(active.id, url));
  }

  function reloadFailed(id: string) {
    patchTab(id, { failed: false });
    guard(tabReload(id));
  }

  // Back/forward inside the page: the mouse side buttons and Alt+Left/Right step this tab's own
  // history and stop there, so the shell's route navigation (#12) never also fires.
  const stepTab = (dir: "back" | "forward"): void => {
    if (active === null || agentLocked) return;
    if (dir === "back" && active.canGoBack) guard(tabBack(active.id));
    if (dir === "forward" && active.canGoForward) guard(tabForward(active.id));
  };
  const onPointerNav = (e: MouseEvent<HTMLElement>) => {
    if (e.button !== 3 && e.button !== 4) return;
    e.preventDefault();
    e.stopPropagation();
    stepTab(e.button === 3 ? "back" : "forward");
  };
  const onKeyNav = (e: KeyboardEvent<HTMLElement>) => {
    if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    if (isEditableTarget(e.target)) return; // the address field keeps Alt+Arrow for its caret
    e.preventDefault();
    e.nativeEvent.stopPropagation();
    stepTab(e.key === "ArrowLeft" ? "back" : "forward");
  };

  return (
    <section className="browser-page" onMouseUp={onPointerNav} onKeyDown={onKeyNav}>
      <header className="browser-bar">
        <div className="browser-tabs" role="tablist">
          {current.tabs.map((tab) => {
            const row = tab.role === "agent" ? undefined : ownerRows.find((r) => r.tab === tab.id);
            const driving = isDriving(row);
            const hiddenDriven = driving && tab.id !== current.activeId;
            return (
            <div
              key={tab.id}
              className="browser-tab"
              data-active={tab.id === current.activeId}
              data-role={tab.role}
              data-driving={driving ? "true" : undefined}
            >
              {tab.role === "agent" ? (
                <Bot className="browser-tab-badge" aria-label="Agent tab" role="img" size={14}>
                  <title>Agent tab</title>
                </Bot>
              ) : null}
              <button
                type="button"
                role="tab"
                aria-selected={tab.id === current.activeId}
                className="browser-tab-title"
                onClick={() => activate(tab.id)}
              >
                {isBound(row) ? <span className="browser-tab-bound">⛓ </span> : null}
                {tab.title || tab.url || "New tab"}
              </button>
              {hiddenDriven ? (
                <span className="browser-tab-driving" role="img" aria-label="Agent is driving this tab" />
              ) : null}
              <IconButton
                label={`Close ${tab.title || tab.url || "tab"}`}
                icon={X}
                onClick={() => closeTab(tab.id)}
              />
            </div>
            );
          })}
          <IconButton
            label="New tab"
            icon={Plus}
            onClick={() => openTab(project, "about:blank")}
          />
        </div>
        <div className="browser-project">
          <Select
            density="sm"
            mono
            aria-label="Project"
            value={project}
            onChange={(e) => switchProject(e.target.value)}
          >
            <option value={NO_PROJECT}>No project</option>
            {projects.map((p) => (
              <option key={p.project_id} value={p.project_id}>
                {p.project_id}
              </option>
            ))}
          </Select>
        </div>
      </header>

      <div className="browser-toolbar">
        <IconButton
          label="Back"
          icon={ArrowLeft}
          disabled={active === null || agentLocked || !active.canGoBack}
          onClick={() => active && guard(tabBack(active.id))}
        />
        <IconButton
          label="Forward"
          icon={ArrowRight}
          disabled={active === null || agentLocked || !active.canGoForward}
          onClick={() => active && guard(tabForward(active.id))}
        />
        {active?.loading ? (
          <IconButton
            label="Stop"
            icon={Square}
            disabled={agentLocked}
            onClick={() => guard(tabStop(active.id))}
          />
        ) : (
          <IconButton
            label="Reload"
            icon={RotateCw}
            disabled={active === null || agentLocked}
            onClick={() => active && guard(tabReload(active.id))}
          />
        )}
        <form className="browser-omnibox" onSubmit={submit}>
          {active?.secure ? (
            <Lock className="browser-padlock" aria-label="Secure connection" role="img" size={14} />
          ) : (
            <LockOpen className="browser-padlock" aria-label="Connection not secure" role="img" size={14} />
          )}
          <input
            type="text"
            aria-label="Address"
            placeholder="Search or enter address"
            value={draft}
            disabled={active === null || agentLocked}
            onChange={(e) => setDraft(e.target.value)}
          />
          {active !== null && active.role === "owner" ? (
            <TabBindingPicker
              tabId={active.id}
              url={active.url}
              scope={project}
              row={activeRow}
              disabled={ownerDriven}
            />
          ) : null}
        </form>
        {actions}
      </div>

      {error !== null ? <ErrorNote>{error}</ErrorNote> : null}
      {active?.failed ? (
        <p className="browser-crashed" role="alert">
          <span>This tab crashed</span>
          {active.role === "agent" ? null : (
            // A crashed agent tab was reported closed: its session is gone, so it cannot be revived.
            <Button type="button" onClick={() => reloadFailed(active.id)}>
              Reload
            </Button>
          )}
        </p>
      ) : null}
      {active?.role === "agent" ? (
        <AgentControlBar
          key={active.id}
          tab={active}
          highlight={highlightControl}
          onOpenInMyTabs={openInMyTabs}
        />
      ) : null}
      {activeRow !== undefined && isBound(activeRow) && activeRow.state !== "idle" ? (
        <OwnerAgentBar key={activeRow.tab} row={activeRow} />
      ) : null}

      <div className="browser-content" data-driving={ownerDriven ? "true" : undefined}>
        {runtimeMissing ? (
          <p
            className="browser-message"
            role="alert"
            title="The browser cannot show pages without the Microsoft WebView2 Runtime. Install it and restart the app."
          >
            WebView2 Runtime missing
          </p>
        ) : (
          <>
            <div ref={placeholder} className="browser-placeholder" data-testid="browser-placeholder" />
            {active === null ? (
              <div className="browser-empty">
                <StateView
                  kind="empty"
                  title={project === NO_PROJECT ? "No tabs open outside a project." : "No tabs open in this project."}
                  action={
                    <Button type="button" onClick={() => openTab(project, "about:blank")}>
                      New tab
                    </Button>
                  }
                />
              </div>
            ) : null}
          </>
        )}
      </div>
    </section>
  );
}
