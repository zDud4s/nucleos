import { useMemo, type ReactNode } from "react";
import { Outlet, useNavigate, useRouter, useRouterState } from "@tanstack/react-router";
import { useAllChats } from "../data/chats";
import { mostUrgentCapture, useOpenCaptures } from "../data/captures";
import { useHotkeyRegistration } from "../data/hotkeys";
import { POLL } from "../data/poll";
import { useProjects, useSystemHealth, wantsAttention } from "../data/system";
import { useWaitingCount } from "../data/waiting";
import { useHistoryNavigation } from "../lib/useHistoryNavigation";
import { useIsPhone } from "../lib/useIsPhone";
import { useKeyboardInset } from "../lib/useKeyboardInset";
import { isRemote } from "../remote/host";
import { useTowerLink } from "../remote/connection";
import { TowerBanner } from "../remote/TowerBanner";
import { unreadTotal } from "../lib/turns";
import { PageTransition, PaletteProvider, usePaletteGroup, type PaletteGroup } from "../ui";
import { AttentionHeartbeat } from "./AttentionHeartbeat";
import { BrowserBridge } from "./BrowserBridge";
import { ConnectionGate } from "./ConnectionGate";
import { ConversationChord } from "./ConversationChord";
import { DesktopNotifier } from "./DesktopNotifier";
import { OverlayProvider } from "../ui/overlay";
import { GlobalSearch } from "./GlobalSearch";
import { DictationProvider, PageDictationShortcuts } from "./Dictation";
import { KillSwitchControl } from "./KillSwitchControl";
import { NotificationsDrawer } from "./NotificationsDrawer";
import { OwnerDecisionsInbox } from "./OwnerDecisionsInbox";
import { ShellBriefing } from "./BriefingPanel";
import { QuotaNotch } from "./QuotaNotch";
import { useNotchMode, useSetNotchMode } from "./notch-mode";
import { useScreenLine } from "./screen-line";
import { useNotchPlace } from "./notch-place";
import { SandboxBanner } from "./SandboxBanner";
import { Sidebar } from "./Sidebar";
import { UpdateNotice } from "./UpdateNotice";
import { NAV_ITEMS } from "./nav";
import { PageTitleProvider } from "./phone/page-title";
import { TabBar } from "./phone/TabBar";
import { TopBar } from "./phone/TopBar";

/**
 * Everything that is true on every page.
 *
 * The rail on the left, the page on the right, the handshake in front of both,
 * and the heartbeat that tells the núcleo whether anyone is watching.
 */
export function AppShell() {
  return (
    <ConnectionGate>
      <Frame />
    </ConnectionGate>
  );
}

/**
 * The shell proper, and the reason it is a separate component: its queries must
 * not start until the gate has let us through.
 *
 * Written the other way round — hooks in `AppShell`, gate in its return — the
 * roster and the badge counts would poll every three seconds *behind* a
 * takeover that exists precisely because the daemon is not answering, filling
 * the log with failures nobody can act on.
 */
function Frame() {
  // Mouse back/forward buttons and Alt+Left/Right walk the router's memory history (#12).
  const { history } = useRouter();
  useHistoryNavigation(history);
  // The page entrance replays per section ("/runs", "/projects"), not per tab inside one.
  const section = useRouterState({ select: (state) => state.location.pathname.split("/")[1] ?? "" });
  /**
   * Whether anything in the machine wants looking at, for the rail's one dot.
   *
   * Not `useHealth()`: `ConnectionGate` renders this component only once that query has answered
   * `true`, so "health is false" could never fire here. The subsystem readout is the daemon's own
   * aggregate (sqlite, CLI binary, credential manager, worktree disk, sidecars, transcriber); which
   * of its statuses counts as trouble is `wantsAttention`'s to say, in the file that owns the type.
   *
   * Asked at the slow cadence; the System page asks fast while open, off the same cache entry.
   */
  const health = useSystemHealth(POLL.slow);
  /** The six decision lists share one count, so the rail cannot drift from Waiting. */
  const waiting = useWaitingCount();
  const navigateTo = useNavigate();
  // The decisions badge leads to the Decisions section of Waiting; the section is rendered after
  // the route settles, so the scroll waits one frame.
  const openDecisions = () => {
    void navigateTo({ to: "/waiting" }).then(() => {
      requestAnimationFrame(() =>
        document.getElementById("waiting-decisions")?.scrollIntoView({ block: "start" }),
      );
    });
  };
  /**
   * Unread turns, summed across every conversation. `undefined` until the list has answered once,
   * read through `unreadTotal` rather than `.length` because a chat's badge is `waiting`.
   */
  const chats = useAllChats();
  /** Open capture requests, the Brain badge — absent until the list has answered once. */
  const captures = useOpenCaptures();
  /**
   * The roster, for the sidebar's project switcher.
   *
   * The same query the roster page and the pending counts read, so no extra request. `undefined`
   * until it has answered once: "you have no projects" would be a claim made before any answer.
   */
  const projects = useProjects();
  /**
   * The three global chords, registered here because every page is inside this component (from the
   * Voice page they would not exist until it was opened; see `data/hotkeys.ts`).
   */
  useHotkeyRegistration();
  // Structure is decided here, appearance by CSS: the rail on a desktop, the top and tab bars on a
  // phone — never both, so a hidden one is not still in the tab order.
  const phone = useIsPhone();
  const badges = {
    proposals: waiting,
    chats: chats.data === undefined ? undefined : unreadTotal(chats.data),
    captures: captures.data === undefined ? undefined : captures.data.length,
  };
  const urgentCapture = mostUrgentCapture(captures.data);
  const projectEntries = projects.data?.map((project) => ({
    id: project.project_id,
    mode: project.mode,
    pending: project.open_review_items,
  }));
  const systemAlert = wantsAttention(health.data);

  return (
    <OverlayProvider>
    <PaletteProvider>
      {/*
        Around everything, because the dictation chords are answered on every page and the Voice page
        draws what they did — see `Dictation.tsx`.
      */}
      <DictationProvider>
      <PageTitleProvider>
      <div className="app-shell">
        {phone ? <KeyboardInset /> : null}
        <AttentionHeartbeat />
        <DesktopNotifier />
        <BrowserBridge />
        <ConversationChord />
        <PageDictationShortcuts />
        <Destinations />
        <GlobalSearch />
        {phone ? null : (
        <Sidebar
          urgentCapture={urgentCapture}
          badges={badges}
          projects={projectEntries}
          systemAlert={systemAlert}
          besideSystem={
            <>
              <NotificationsDrawer />
              <OwnerDecisionsInbox onOpen={openDecisions} />
              <ShellBriefing />
            </>
          }
        >
          {/*
            The connection line used to be here, and it was removed on 2026-09-05
            because it could only ever say one thing.

            `ConnectionGate` wraps this whole component and `read()` returns
            "through" only when `health.data === true`; every other reading —
            connecting, unreachable, unauthorised — replaces the entire window with
            a takeover. So by the time the rail is on screen the daemon is
            answering by construction, and a status line inside it was a green dot
            that had no second state to show. The two states worth seeing are shown
            where they take over the screen, which is where somebody can act on
            them.
          */}
          {/*
            The update notice, then the stop, and nothing else. The drawer moved
            up into System's row on 2026-10-05 (see `besideSystem`).

            The budget line was the third thing here and came out on 2026-09-05 on
            the owner's call. Unlike the connection line above it, it was not dead —
            it said something true — it was just not worth a permanent row: the
            figure is already on Home, Fleet, Autopilot, System and a project's
            Estado mode, all of which are places somebody goes to think about
            spending. A rail is for getting somewhere and for stopping the machine.

            The drawer is above the kill switch and never below it. The switch is
            the one control that must be reachable without aiming, from every page,
            and inserting anything under it would move it off the bottom edge
            people already know — the drawer is somewhere you choose to go, which
            is a lower claim on the footer than the emergency stop has.
          */}
          <UpdateNotice />
          {/*
            The break this footer actually has. Everything above it is somewhere to
            go or something to read; below it is the one control that stops the
            machine, and it gets the width and the distance that says so.
          */}
          <hr className="nav-rule" />
          <KillSwitchControl />
        </Sidebar>
        )}
        {/*
          The gutter the contained notch stands in, reserved in BOTH modes. It used to be asked for
          only while the notch was contained, and that made moving the notch move the app: the page
          is centred in whatever the main column leaves it, so 5rem arriving or leaving on the right
          slid every page sideways by half of that the moment the notch floated out or docked back.
          The owner's call: moving the notch must not move anything else. With the notch floating
          the strip is empty — and on a maximised window it is still where the floating notch sits.
        */}
        <Main
          className={phone ? "app-main" : "app-main app-main-notched"}
          bar={phone ? <TopBar projects={projectEntries} /> : null}
        >
                    <SandboxBanner />
          {/*
            The notch, contained. Against the right edge of the window rather than inside the page,
            because it is about the machine and not about whatever page is open — and because that
            is the edge the floating window hangs from too, so the drawing does not move between
            the two hosts.
          */}
          {phone ? null : <ContainedNotch />}
          <div className="app-page">
            <PageTransition routeKey={section}>
              <Outlet />
            </PageTransition>
          </div>
        </Main>
        {phone ? (
          <TabBar
            badges={badges}
            urgentCapture={urgentCapture}
            systemAlert={systemAlert}
            onOpenDecisions={openDecisions}
          />
        ) : null}
      </div>
      </PageTitleProvider>
      </DictationProvider>
    </PaletteProvider>
    </OverlayProvider>
  );
}

/** Writes `--kb` while the on-screen keyboard is up; mounted on a phone only. */
function KeyboardInset() {
  useKeyboardInset();
  return null;
}

/**
 * The page column. On the remote it also carries the tower flag, and marks the page stale while the
 * link is down (`app.css` dims it); the desktop app renders a plain `main` and asks nothing.
 */
function Main({ className, bar, children }: MainProps) {
  if (!isRemote())
    return (
      <main className={className}>
        {bar}
        {children}
      </main>
    );
  return (
    <RemoteMain className={className} bar={bar}>
      {children}
    </RemoteMain>
  );
}

/** `bar` is the phone's top bar: the tower banner comes after it, so the two stack. */
type MainProps = { className: string; bar: ReactNode; children: ReactNode };

function RemoteMain({ className, bar, children }: MainProps) {
  const { state } = useTowerLink();
  return (
    <main className={className} data-stale={state === "down" ? "true" : undefined}>
      {bar}
      <TowerBanner />
      {children}
    </main>
  );
}

/**
 * The quota notch, when the owner keeps it inside the app.
 *
 * Drawn only once the mode has answered `contained`: a contained one drawn "until we know" would
 * show the same reading twice on every launch with the notch floating.
 */
function ContainedNotch() {
  const mode = useNotchMode();
  const setMode = useSetNotchMode();
  // Which edge and where along it the owner dragged it, shared with the floating window through
  // storage.
  const [place, movePlace] = useNotchPlace();
  // The line the floating notch hangs from, so docking it here does not move it along its edge.
  const line = useScreenLine(mode === "contained", place.along, place.edge);
  if (mode !== "contained") return null;
  return (
    <QuotaNotch
      host="contained"
      line={line}
      place={place}
      onPlace={movePlace}
      onMove={() => void setMode("global").catch(() => {})}
    />
  );
}

/**
 * The nineteen places the rail goes, contributed to the palette exactly the way
 * a page contributes its own rows.
 *
 * It renders nothing, and lives here rather than in `ui/Palette.tsx` because the primitive imports
 * nothing from `app/`; a palette that knew the nav table would be a second registration mechanism.
 */
function Destinations() {
  const navigate = useNavigate();
  const group = useMemo<PaletteGroup>(
    () => ({
      id: "go",
      heading: "Go to",
      items: NAV_ITEMS.map((item) => ({
        id: item.id,
        label: item.label,
        /* The label, and nothing else the rail holds: a path is not a word
           anybody types, and `nav.ts` carries the only human-readable name this
           shell has for a route — `router.tsx` has no titles. */
        match: item.label,
        run: () => void navigate({ to: item.path }),
      })),
    }),
    [navigate],
  );

  usePaletteGroup(group);
  return null;
}
