import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type Dispatch,
  type RefObject,
  type SetStateAction,
} from "react";
import { createPortal, flushSync } from "react-dom";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { useQueryClient } from "@tanstack/react-query";
import { keys } from "../data/keys";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuRadioGroup,
  DropdownMenuCheckboxItem,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from "../ui/vendor/dropdown-menu";
import {
  ArrowUp,
  ChevronDown,
  Clock,
  FolderOpen,
  Mic,
  MicOff,
  MoreHorizontal,
  PanelRightClose,
  PanelRightOpen,
  ChevronRight,
  FileMinus,
  FilePen,
  FilePlus,
  FileSymlink,
  GitCompareArrows,
  SquarePen,
  X,
} from "lucide-react";
import { apiFetch, isApiRefusal } from "../data/client";
import { registerPrefetcher } from "../lib/prefetch";
import { useIsPhone } from "../lib/useIsPhone";
import { useOptimisticMutation } from "../lib/optimistic";
import { usePageKeys } from "../project/pageKeys";
import { newIdempotencyKey } from "../lib/idempotency";
import { useGuardedAction } from "../lib/useGuardedAction";
import { SlashCard, sourceLabel } from "../chats/SlashCard";
import { McpMenuItems } from "../chats/McpPanel";
import {
  useArchiveChat,
  useChatCommand,
  type CommandCard,
  type CommandRefusal,
  useAssistantModels,
  useModelGroups,
  useChatTranscript,
  useIdeConversation,
  useIdeSessions,
  useSetChatProject,
  useSetPermissionMode,
  useWireChatTools,
  useSeedChatWorkflow,
  useWireIdeSessionTools,
  useAnswerAsk,
  useChatCommands,
  useCommands,
  useChatDiff,
  useChatFiles,
  useChatProject,
  useDropQueued,
  useForwardAsMessage,
  useForwardTurn,
  useLiveTurn,
  useRelayChain,
  useLocalModel,
  useLocalPull,
  useLocalSize,
  usePullLocalModel,
  usePatchChat,
  usePostChatSeen,
  usePostChatTitle,
  useSendMessage,
  useStartConversation,
  useAllChats,
  useStopTurn,
  useSayNow,
  type Attachment,
  type ChatSummary,
  type PermissionMode,
  type Subagent,
  useClearContext,
  useDeniableTools,
  useFreshContext,
  useSetChatAutoCompact,
  useOlderTurns,
  linkSaidHit,
  useSaidAll,
  useTurnTools,
  type SaidHitFrom,
  type Command,
  type Exchange,
  type Ask,
  type Mention,
  type Waiting,
  type IdeSession,
  type ToolCall,
  type Turn,
} from "../data/chats";
import { type RelaySent } from "../lib/turns";
import { chatKey, chatMachineOf, rememberChatMachine, useChatMachine } from "../data/chatMachines";
import { useMachines } from "../data/machines";
import { MachinePicker, useNewWorkMachine } from "../chats/MachinePicker";
import { type ChatNotice } from "../data/chats";
import { Image, Skeleton, Tip, toastManager, useUndoable, usePaletteGroup, usePaletteQuery } from "../ui";
import {
  anyTurnLive,
  marksBetween,
  planOf,
  turnIsLive,
  type Mark,
  type RelayedFrom,
  type Todo,
} from "../lib/turns";
import { AnswerBlock, AskedBubble, Rich } from "../chats/MessageList";
import { ComposerBox } from "../chats/ComposerBox";
import {
  commandAt,
  mentionAt,
  slashEscape,
  withCommand,
  withMention,
} from "../lib/mention";
import { fetchFileBlob } from "../data/files";
import { attachmentFrom, isPicture } from "../lib/picture";
import { PlusMenu } from "../chats/PlusMenu";
import { Slider } from "../ui/Slider";
import { ProviderMark } from "../ui/ProviderMark";
import { useWidth } from "../ui/useWidth";
import { displayName } from "../lib/modelName";
import { diffFiles, type DiffFile, type FileChange } from "../lib/diff";
import { Diff } from "../ui/Diff";
import { Popover as PopoverPrimitive } from "radix-ui";
import { useDictation, type DictationView } from "../data/dictation";
import { revise, type Provisional } from "../lib/provisional";
import type { LocalPull, ModelChoice, ModelGroup } from "../data/chats";
import { routeOf, splitByRoute } from "../chats/model-routes";
import {
  Button,
  ConfirmButton,
  Modal,
  CopyButton,
  CostLine,
  Callout,
  LogoMark,
  ErrorNote,
  IconButton,
  Quiet,
  RefusalNote,
  StateView,
  RelativeTime,
  Select,
  StaleNote,
} from "../ui";
import { elapsedText } from "../lib/when";
import { plural } from "../lib/plural";
import { useNow } from "../lib/useNow";
import { tokenCount } from "../ui/readings";
import { SessionColumn } from "../chats/SessionColumn";
import { ChatTabs } from "../chats/ChatTabs";
import { ChatChips, ParallelHint } from "../chats/AgentMap";
import { UntrustedNotice } from "../chats/UntrustedNotice";
import { ProjectPicker } from "../chats/ProjectPicker";
import { holdMessage, takeHeld, useHeldMessage } from "../chats/held";
import { clearDraft, readDraft, readScroll, saveDraft, saveScroll } from "../chats/drafts";
import { useChatTabs } from "../chats/tabs";
import { DAEMON_NAME } from "../copy";
import { MoveChatDialog } from "./MoveChat";

/** The short label over a turn of the background service. `DAEMON_NAME` is too long for a turn label. */
const SPEAKER_LABEL = "service";

import "./chats.css";

/** Hovering "Chats" in the sidebar warms the conversation list under the key `useChats` reads. */
registerPrefetcher("/chats", (qc) =>
  qc.prefetchQuery({
    queryKey: keys.chats.all,
    queryFn: () => apiFetch<ChatSummary[]>("/assistant/chats"),
    staleTime: 5_000,
  }),
);

/** The `@container chats` fold in `chats.css`, in rem. */
const RAIL_FOLD_REM = 54;

function railFoldWidth(): number {
  const rootPx = Number.parseFloat(getComputedStyle(document.documentElement).fontSize);
  return RAIL_FOLD_REM * (rootPx > 0 ? rootPx : 16);
}

/**
 * Chats — one master-detail page serving `/chats` and `/chats/$chatId`.
 *
 * The list is always on screen, so navigating between two conversations never blanks the thing
 * navigated from. `$chatId` only changes the second column: a Teach when nothing is chosen, else
 * the transcript and composer beside the list.
 *
 * Only the open conversation's "thinking…" state is knowable: `GET /assistant/chats` carries no
 * turn-level state, and `GET /assistant/chats/{chat_id}` is fetched per conversation. So the
 * transcript query is lifted here and its liveness threaded down to the one list row it can speak to.
 */
export function Chats() {
  const params = useParams({ strict: false }) as { chatId?: string };
  const chatId = params.chatId ?? null;

  const chats = useAllChats();
  const transcript = useChatTranscript(chatId);

  const rows = chats.data ?? [];
  const stale = chats.isError && chats.data !== undefined;
  const selectedLive = chatId !== null && anyTurnLive(transcript.data?.turns);
  const summary =
    chatId === null ? undefined : rows.find((row) => row.chat_id === chatId);

  /**
   * The list is a panel you open. Open by default so a first visit finds a conversation without
   * knowing a shortcut; closed, the transcript gets the whole width.
   */
  // Shut on a phone, and while the page is narrow enough for the list to fold into a drawer
  // (`chats.css`), or it would open covering the conversation. The width is measured on the same box
  // the container query measures; a click of the switch wins over both.
  const phone = useIsPhone();
  const { ref: appRef, width: appWidth } = useWidth<HTMLDivElement>(Number.POSITIVE_INFINITY);
  const [railChoice, setRailOpen] = useState<boolean | null>(null);
  const railOpen = railChoice ?? (!phone && appWidth > railFoldWidth());
  // On a phone the list covers the whole conversation, so picking from it has to shut it.
  const shutRailOnPhone = () => {
    if (phone) setRailOpen(false);
  };
  /**
   * The editor conversation being considered, if any.
   *
   * State and not a route: an editor session is a file on this machine with no id here until
   * somebody picks it up.
   *
   * **It outranks the route, so everything that opens a conversation has to clear it**
   * (`openingAChat` below). A `<Link>` cannot clear state on the way past, so without that the URL
   * changed and the row lit up while the editor session stayed on screen.
   *
   * Two exits: the session becoming a chat (it then has a URL), or a chat being opened instead.
   */
  const [pickingUp, setPickingUp] = useState<string | null>(null);
  /**
   * Every way a conversation gets opened runs through here: a list row, a palette entry, a turn
   * found by searching. One function states the invariant "the editor preview does not survive
   * opening a conversation" once.
   *
   * It does not navigate: rows stay real `<Link>`s so middle-click and copy-link keep working.
   */
  const openingAChat = () => {
    setPickingUp(null);
    shutRailOnPhone();
  };
  /**
   * A turn picked out of a search, waiting for its conversation to be on screen.
   *
   * Stamped like `reuse`: finding the SAME turn twice is real, and an effect watching only the id
   * would fire once. Held here because the palette closes on the way.
   */
  const [found, setFound] = useState<{
    chatId: string;
    turnId: number;
    at: number;
  } | null>(null);
  const navigate = useNavigate();
  /**
   * The conversations held open as tabs. Whether a tab is open lives only here and in
   * `localStorage`: the daemon knows nothing of it, so an archived or deleted chat is dropped
   * against the list once that has loaded.
   */
  const tabs = useChatTabs();
  const openTab = tabs.open;
  const pruneTabs = tabs.prune;
  useEffect(() => {
    if (chatId !== null) openTab(chatId);
  }, [chatId, openTab]);
  useEffect(() => {
    // The open conversation is always known, even when the list was fetched before it existed.
    if (chats.data !== undefined)
      pruneTabs([...chats.data.map((row) => row.chat_id), ...(chatId === null ? [] : [chatId])]);
  }, [chats.data, chatId, pruneTabs]);
  /** Closing the open tab moves to its neighbour, or back to the front door when it was alone. */
  const closeTab = (id: string) => {
    const next = tabs.close(id, chatId);
    if (id !== chatId) return;
    void navigate({ to: next === null ? "/chats" : `/chats/${next}` });
  };
  const unseen = rows.reduce((total, row) => total + row.waiting, 0);
  const query = usePaletteQuery();
  const said = useSaidAll(query);
  const needle = query.trim().toLowerCase();

  // Matched here rather than by cmdk, and `shouldFilter={false}` below is the other half of that.
  // The hits underneath were matched by the daemon against the whole text of a conversation, which
  // is text this list does not have — left to cmdk they would be filtered out again for not
  // containing the query in their own visible row.
  const named = rows.filter((row) => {
    if (needle === "") return true;
    const name = row.title ?? row.first_message ?? "New conversation";
    return `${name} ${row.cwd ?? ""}`.toLowerCase().includes(needle);
  });
  const hits = said.data ?? [];
  const silent = said.failedMachines;

  usePaletteGroup({
    id: ["chats", "named"].join("-"),
    heading: "Conversations",
    items: named.map((row) => {
      const name = row.title ?? row.first_message ?? "New conversation";
      return {
        id: `chat-${row.chat_id}`,
        label: <>
          <span className="chats-palette-title">{name}</span>
          {row.cwd !== null && <span className="chats-palette-where">{row.cwd}</span>}
          {row.waiting > 0 && <span className="chats-palette-waiting">{row.waiting}</span>}
        </>,
        match: `${name} ${row.cwd ?? ""}`,
        run: () => {
          openingAChat();
          void navigate({ to: `/chats/${row.chat_id}` });
        },
      };
    }),
  });
  // #3/#4: "New chat" in the palette, and the key it prints bound on the page.
  const newChat = () => {
    openingAChat();
    void navigate({ to: "/chats" });
  };
  const openSessions = () => void navigate({ to: "/operation", search: { layer: "agents" } });
  usePaletteGroup({
    id: "chats-actions",
    heading: "Quick actions",
    items: [
      { id: "chats-new", label: "New chat", match: "new chat conversation", shortcut: "N", run: newChat },
      { id: "chats-fleet", label: "Open agent sessions", match: "open agent sessions fleet", shortcut: "F", run: openSessions },
    ],
  });
  usePageKeys({ n: newChat, f: openSessions });
  usePaletteGroup(
    hits.length === 0 && silent.length === 0
      ? null
      : {
          id: "chats-said",
          heading: "Said in a conversation",
          prematched: true,
          items: [
            ...hits.map((hit) => ({
              id: `said-${hit.machine}-${hit.turn_id}`,
              label: <SaidRow hit={hit} />,
              match: hit.excerpt,
              run: () => {
                // Before navigating, so the turn jump and the transcript read reach the right machine.
                linkSaidHit(hit);
                openingAChat();
                void navigate({ to: `/chats/${hit.chat_id}` });
                setFound({ chatId: hit.chat_id, turnId: hit.turn_id, at: Date.now() });
              },
            })),
            ...silent.map((machine) => ({
              id: `said-silent-${machine.id}`,
              label: <span className="chats-palette-said-text">{machine.name} is not reachable</span>,
              match: `${machine.name} is not reachable`,
              // Informational: listed, but not something to choose.
              disabled: true,
              run: () => {},
            })),
          ],
        },
  );

  /** The conversation the page is about, when there is one; `null` on the front door. */
  const open = pickingUp === null && chatId !== null ? (summary ?? null) : null;

  return (
    /* The class that turns this route from a document into an application: see `.chats-app`, which
       stops the shell scrolling the whole page and hands the height to the two columns below. */
    <div className="chats-app" ref={appRef}>
      {/* No header band. The page's top row is the tabs bar, and the conversation's own controls
          ride in it — so the heading the outline needs is said to a screen reader only. The
          subject is the conversation on screen when there is one, and "Chats" when there is not. */}
      <h1 className="sr-only">
        {open === null ? "Chats" : (open.title ?? "New conversation")}
      </h1>

      <div
        className={
          railOpen ? "chats-layout" : "chats-layout chats-layout-alone"
        }
      >
      <div className="chats-main">
      {/* The page's top row, across the conversation column: the open conversations as tabs and, at the end,
          the switch that folds the list away and brings it back. Nothing about ONE conversation is
          here — that is the conversation's own head (`ConversationHead`). */}
      <div className="chats-topbar">
        <ChatTabs
          tabs={tabs.tabs}
          rows={rows}
          current={pickingUp === null ? chatId : null}
          selectedLive={selectedLive}
          onOpenChat={openingAChat}
          onClose={closeTab}
        />
        <div className="chats-topbar-side">
          {railOpen ? (
            <IconButton
              label="Hide conversations"
              icon={PanelRightClose}
              onClick={() => setRailOpen(false)}
            />
          ) : (
            /* Never only a shortcut: a closed list with no visible way to reopen it is a dead end. */
            <span className="chats-topbar-show">
              <IconButton
                /* The count is in the name, because the badge beside the glyph is drawn for
                   the eye only — "Show conversations" and "5" would otherwise read as one word. */
                label={
                  unseen > 0
                    ? `Show conversations, ${unseen} unseen`
                    : "Show conversations"
                }
                icon={PanelRightOpen}
                onClick={() => setRailOpen(true)}
              />
              {/* Answers that landed while you were elsewhere. Shown here precisely because the
                  list they are in is closed. */}
              {unseen > 0 && (
                <span className="chats-unseen" aria-hidden="true">
                  {unseen}
                </span>
              )}
            </span>
          )}
        </div>
      </div>

      {stale && <StaleNote dataUpdatedAt={chats.dataUpdatedAt} />}
      {chats.isError && chats.data === undefined && (
        <ListError error={chats.error} onRetry={() => void chats.refetch()} />
      )}

        <div className="chats-detail">
          {/* An editor conversation opens in this column like any other, because to the person
              looking at the list it IS any other — see `EditorDetail`. */}
          {pickingUp !== null && (
            <EditorDetail
              key={pickingUp}
              sessionId={pickingUp}
              onOpened={(opened) => {
                setPickingUp(null);
                void navigate({ to: `/chats/${opened}` });
              }}
            />
          )}
          {pickingUp === null && chatId === null && <NothingOpen />}
          {pickingUp === null && chatId !== null && (
            <ChatDetail
              key={chatId}
              chatId={chatId}
              summary={summary}
              transcript={transcript}
              /* Only when it is THIS conversation's turn. A jump left over from a search in
                 another chat would otherwise hunt for an id that is not on the page. */
              find={found !== null && found.chatId === chatId ? found : null}
            />
          )}
        </div>
      </div>

        {railOpen && (
          /* The ground that tells the list from the thread. See `.chats-rail`: it sits on the
             RIGHT, after the conversation. */
          <div className="chats-rail">
            <SessionColumn
              rows={rows}
              answered={chats.data !== undefined}
              selected={chatId}
              selectedLive={selectedLive}
              pickingUp={pickingUp}
              onPickUp={(sessionId) => {
                setPickingUp(sessionId);
                shutRailOnPhone();
              }}
              onOpenChat={openingAChat}
              onNew={() => {
                openingAChat();
                void navigate({ to: "/chats" });
              }}
              openTabs={tabs.tabs}
            />
          </div>
        )}
      </div>
    </div>
  );
}

/**
 * Where this conversation runs, as one line at the end of the tabs strip.
 *
 * The directory is named only when settled; otherwise `Project` in the transcript explains it.
 * The `ProjectChanges` chip needs only a folder, so it shows whenever there is one.
 *
 * A second reader of `useChatProject`, never a second source: both this and the menu below read
 * one react-query cache entry.
 */
/**
 * The open conversation's own head, one quiet line above its record: where it runs, and at the end
 * what is done to it as a whole, its changes and its settings. Not in the tabs row, which says WHICH
 * conversation. The cache and the agents are in the box, beside the effort: they are about the
 * next message.
 */
function ConversationHead({ chatId }: { chatId: string }) {
  const rooted = (useChatProject(chatId).data?.cwd ?? null) !== null;
  return (
    <header className="chats-conv-head">
      <div className="chats-conv-facts">
        <ChatWhere chatId={chatId} />
      </div>
      <div className="chats-conv-acts">
        {rooted && <ProjectChanges chatId={chatId} />}
        <ChatMenu chatId={chatId} />
      </div>
    </header>
  );
}

function ChatWhere({ chatId }: { chatId: string }) {
  const project = useChatProject(chatId);
  const cwd = project.data?.cwd ?? null;
  const tools = project.data?.tools ?? false;
  if (cwd === null || !tools) return null;
  return (
    <p className="chats-where" title={cwd}>
      {folderName(cwd)}
    </p>
  );
}

/** The last segment of a folder path, either slash; the path itself when it has none. */
export function folderName(path: string): string {
  const parts = path.split(/[\\/]+/).filter((part) => part !== "");
  return parts[parts.length - 1] ?? path;
}

function ListError({ error, onRetry }: { error: unknown; onRetry: () => void }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} />;
  return (
    <StateView
      kind="error"
      size="inline"
      title={`The ${DAEMON_NAME} is not responding`}
      detail="Nothing is known about your conversations"
      action={<Button onClick={onRetry}>Retry</Button>}
    />
  );
}

/** One search hit: whose half it was, what it said, and which conversation it was said in. */
function SaidRow({ hit }: { hit: SaidHitFrom }) {
  return (
    <span className="chats-palette-said">
      <span className="chats-palette-said-head">
        <span className="chats-palette-said-who">
          {hit.side === "asked" ? "you" : SPEAKER_LABEL}
        </span>
        <span className="chats-palette-title">
          {hit.title ?? "New conversation"}
        </span>
        <RelativeTime at={hit.created_at} />
      </span>
      <span className="chats-palette-said-text">{hit.excerpt}</span>
    </span>
  );
}

/* The column of sessions, its rows and the editor rows now live in `chats/SessionColumn`;
   `mergeRows` is re-exported so existing imports keep working. */
export { mergeRows, type ListRow } from "../chats/SessionColumn";

/* ------------------------------------------------------ new conversation -- */

/* `NewChatForm` — two radio buttons for the model and a Start — stood here. The sidebar's button
   opens an empty chat now and the model is chosen in the box, so there is no form to fill in
   before saying the first thing. */
/**
 * What continuing this session would carry, and whether that is more than the daemon will resume.
 *
 * A resume re-sends the whole window as fresh input, and a session last touched days ago has
 * nothing cached (a ~180k session billed $1.72 for a one-word answer), so the cost is said up front.
 *
 * Two futures: nearly every conversation continues where it left off, in a window widened to hold
 * it, costing its context on the first turn. Past the largest window any model has, it is handed
 * the last few exchanges instead; that threshold is near 190k, which is arithmetic.
 */
function WhatItCarries({
  view,
}: {
  view: ReturnType<typeof useIdeConversation>;
}) {
  const carries = view.data?.context_estimate ?? null;
  if (carries === null) return null;
  const ceiling = view.data?.largest_window ?? null;
  const k = (n: number) => `${(n / 1000).toFixed(1)}k`;
  const over = ceiling !== null && carries > ceiling;
  return (
    <p className={over ? "chats-carries chats-carries-over" : "chats-carries"}>
      {`about ${k(carries)} of context`}
      {over
        ? ", larger than any window a model has, so picking it up hands the model the last few exchanges instead"
        : ", picked up where it left off, in a window wide enough to hold it"}
    </p>
  );
}

/**
 * An editor conversation, opened here exactly as one of this app's own.
 *
 * Two kinds of row that look identical must not open two kinds of thing, so this is `ChatDetail`'s
 * skeleton filled from a different source: a name, the folder, what was said, and a box to type in.
 * The pick-up is the first thing you say, as at the front door.
 *
 * What the pick-up carries and whether the folder gives it tools are notes above the conversation.
 * Nothing is spent until somebody speaks: opening one reads a file and bills nothing.
 *
 * After the first message this view is replaced by `ChatDetail` on the new conversation, which
 * draws the same lines in the same order; the seam is meant to be invisible.
 */
function EditorDetail({
  sessionId,
  onOpened,
}: {
  sessionId: string;
  onOpened: (chatId: string) => void;
}) {
  const sessions = useIdeSessions(true, true);
  // Watched, not merely read: this may be being typed into in the editor while it is on screen.
  const said = useIdeConversation(sessionId, true);
  const start = useStartConversation();
  const { box, noteScroll, keepUp } = useFollowsItsEnd();
  const zoom = useChatZoom();
  const chosen = (sessions.data ?? []).find(
    (session) => session.session_id === sessionId,
  );

  // Above the early return (rules of hooks). A conversation opened from the editor has a long
  // history whose last line is the unread one, so it must open at its end.
  useLayoutEffect(() => {
    keepUp();
  }, [keepUp, sessionId, said.data]);

  if (chosen === undefined) {
    return (
      <section className="chats-detail-inner">
        <div className="chats-scroll">
          {sessions.data === undefined && !sessions.isError ? (
            <Skeleton
              label="Reading your editor sessions"
              variant="cards"
              count={3}
              gridClassName="chats-turns"
              height="5rem"
            />
          ) : (
            <ErrorNote>
              that conversation is not on this machine any more
            </ErrorNote>
          )}
        </div>
      </section>
    );
  }

  return (
    <section className="chats-detail-inner">
      <div className="chats-detail-head">
        <div className="chats-title">
          {/* Not a rename button. There is no row to write a name to until the first message
              opens one, and a control that silently does nothing is worse than none. */}
          <p className="chats-title-name chats-title-fixed">
            {chosen.title ?? chosen.session_id}
          </p>
        </div>
        {/* The same quiet line a conversation has, carrying the one thing that is knowable about
            this one: where it was had. No `⋯` — everything behind it writes to a chat row, and
            there is no chat row yet. */}
        <div className="chats-meta">
          <p className="chats-meta-line">
            <span className="chats-meta-where">{chosen.cwd}</span>
          </p>
        </div>
      </div>

      <div
        className={`chats-scroll ${zoom}`}
        ref={box}
        onScroll={noteScroll}
      >
        {/* Above the conversation, which is where `ChatDetail` puts the equivalent notes about a
            chat's own project. Two things are worth saying before anybody speaks, and both are
            about what the next turn would be, not about what this screen is. */}
        {!chosen.tools && <NoTools session={chosen} />}
        <WhatItCarries view={said} />
        <PickedUp view={said} handed={[]} already={false} />
      </div>

      <StartBox
        pending={start.isPending}
        placeholder="Carry on where you left off…"
        /* The `@` note, corrected for this one case: there IS a folder — it is the one the session
           was had in — and what is missing is a conversation here to ask about it. */
        noFolderNote="Not open here yet"
        /* The one door that can answer this before the conversation exists. `chosen.tools` is the
           same question the turn itself asks, already answered for this session — see
           `OfferedSession`. */
        tools={chosen.tools}
        onSay={(model, effort, mode, text, images) =>
          start.mutate(
            {
              model: model ?? undefined,
              effort: effort ?? undefined,
              permissionMode: mode,
              continueSession: chosen.session_id,
              text,
              images,
            },
            { onSuccess: (opened) => onOpened(opened.chat_id) },
          )
        }
      />
      {start.isError && <CreateRefusal error={start.error} />}
    </section>
  );
}

/**
 * What a conversation continued in this session's project would NOT be able to do, and the one
 * press that fixes it.
 *
 * The daemon hands a continued turn the project's tools only where its classifier hook is wired;
 * a directory without one (every fresh worktree, since `.claude/` is not committed) falls back to
 * the MCP server alone. Said before the pick-up, where it can still change the decision.
 */
function NoTools({ session }: { session: IdeSession }) {
  const wire = useWireIdeSessionTools();

  return (
    <div className="chats-new-notools">
      <Callout tone="paused" role="status">
        this session was had in a folder with no {DAEMON_NAME} hook. Continued here,
        it can talk about the code but <b>cannot read or change any file</b>,
        and cannot run anything
      </Callout>
      <Button
        type="button"
        disabled={wire.isPending}
        onClick={() => wire.mutate(session.session_id)}
      >
        Give it the tools
      </Button>
      {wire.isError && <WireRefusal error={wire.error} cwd={session.cwd} />}
    </div>
  );
}

function WireRefusal({ error, cwd }: { error: unknown; cwd: string }) {
  if (!isApiRefusal(error)) {
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The folder was left alone
      </ErrorNote>
    );
  }
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        conflict: `${cwd}/.claude/settings.json could not be read as JSON, so it was left exactly as it is. Open it and it will say why`,
        not_found: "that session is not on this machine any more",
      }}
    />
  );
}

function CreateRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return (
      <ErrorNote>The {DAEMON_NAME} is not responding. Nothing was opened</ErrorNote>
    );
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        not_found:
          "that session is not on this machine. Pick another, or start fresh",
      }}
    />
  );
}

/* -------------------------------------------------------------- the detail -- */

/**
 * The sizes the conversation is read at, as percentages of the page's own.
 *
 * A ladder and not a multiplier: the CSP has no `unsafe-inline`, so a computed `style` attribute
 * would be dropped and every step would come out at 100. Same reason `.chats-rich-depth-*` is a
 * ladder. Weighted downwards (five steps below, four above) since zooming is mostly to fit MORE.
 */
const ZOOMS = [67, 75, 80, 90, 100, 110, 125, 150, 175, 200] as const;
const ZOOM_REST = 4;
const ZOOM_KEY = "chats.zoom";

/**
 * `Ctrl` and `+`/`-`, but only for the record of the conversation.
 *
 * Not the webview's own zoom, which would scale the whole window; only the CONVERSATION should
 * scale. Listens on `window` because the scrolling box is not focusable. Mounted with the
 * conversation, so it listens only while one is open.
 */
function useChatZoom() {
  const [step, setStep] = useState(() => {
    // `null` handled before `Number` sees it: `Number(null)` is 0, a valid ladder index, which
    // would open at the smallest size. A storage that throws opens at the default size.
    let kept: string | null = null;
    try {
      kept = localStorage.getItem(ZOOM_KEY);
    } catch {
      kept = null;
    }
    const asStep = kept === null ? Number.NaN : Number(kept);
    return Number.isInteger(asStep) && asStep >= 0 && asStep < ZOOMS.length
      ? asStep
      : ZOOM_REST;
  });

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      // `altKey` excluded so this never eats a combination somebody meant for the OS.
      if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
      // `=` as well as `+`, because the unshifted key is what most keyboards actually send, and
      // `_` as well as `-` for the same reason on the other side.
      const move =
        event.key === "+" || event.key === "="
          ? 1
          : event.key === "-" || event.key === "_"
            ? -1
            : event.key === "0"
              ? 0
              : null;
      if (move === null) return;
      event.preventDefault();
      setStep((was) => {
        const next =
          move === 0
            ? ZOOM_REST
            : Math.min(ZOOMS.length - 1, Math.max(0, was + move));
        try {
          localStorage.setItem(ZOOM_KEY, String(next));
        } catch {
          // Full or denied: the zoom still applies for as long as this window lives.
        }
        return next;
      });
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  return `chats-zoom-${ZOOMS[step]}`;
}

/** Nearer the end than this and the reader is reading the end, not passing through it. */
const FOLLOWS_WITHIN_PX = 48;

/**
 * A box that opens at its end and keeps up with it until the reader goes elsewhere in it.
 *
 * A conversation is read at its end, so it opens there.
 *
 * **Scrolls the box by `scrollHeight`, not a sentinel element.** The transcript is not the last
 * thing in the box (a pending question, changed files and the queue are drawn under it), so a
 * sentinel landed short; `scrollHeight` is the end whatever is in it.
 *
 * `follows` stops it fighting the reader: set from where the reader left the box, so scrolling up
 * stops it and scrolling back down restarts it. A ref, not state, to avoid re-rendering the whole
 * transcript on every scroll event.
 */
/**
 * How something deep in the transcript reaches the box it is drawn into.
 *
 * A context and not props: only `LiveAnswer` needs it, under `Transcript` and `TurnBlock`, which
 * have nothing to do with scrolling. The default does nothing, so a live turn drawn outside a
 * scrolling box (a test) does not crash.
 */
const KeepsUp = createContext<() => void>(() => {});

function useFollowsItsEnd() {
  const box = useRef<HTMLDivElement | null>(null);
  const follows = useRef(true);

  /** Belongs on the box's own `onScroll`. Where the reader is is what decides this. */
  const noteScroll = useCallback(() => {
    const b = box.current;
    if (b === null) return;
    follows.current =
      b.scrollHeight - b.clientHeight - b.scrollTop <= FOLLOWS_WITHIN_PX;
  }, []);

  const keepUp = useCallback(() => {
    const b = box.current;
    if (b === null || !follows.current) return;
    b.scrollTop = b.scrollHeight;
  }, []);

  // Content grows with no render of the page: an image decoding, a code block rewrapping after a
  // resize, a tool's output opening. Only the box's own content resizing says so, so each of its
  // children is watched. The observers are built once per mounted element, not once per render
  // (a streamed chunk renders the page every few milliseconds); a MutationObserver on the box
  // picks up the children that come and go.
  const watched = useRef<{ el: HTMLDivElement; teardown: () => void } | null>(null);
  useEffect(() => {
    if (typeof ResizeObserver === "undefined") return;
    const b = box.current;
    if (watched.current?.el === b) return;
    watched.current?.teardown();
    watched.current = null;
    if (b === null) return;
    const watcher = new ResizeObserver(() => keepUp());
    const attach = () => {
      watcher.disconnect();
      for (const child of Array.from(b.children)) watcher.observe(child);
    };
    attach();
    const mutations =
      typeof MutationObserver === "undefined" ? null : new MutationObserver(attach);
    mutations?.observe(b, { childList: true });
    watched.current = {
      el: b,
      teardown: () => {
        mutations?.disconnect();
        watcher.disconnect();
      },
    };
  });
  useEffect(
    () => () => {
      watched.current?.teardown();
      watched.current = null;
    },
    [],
  );

  return { box, follows, noteScroll, keepUp };
}

function ChatDetail({
  chatId,
  summary,
  transcript,
  find,
}: {
  chatId: string;
  summary: ChatSummary | undefined;
  transcript: ReturnType<typeof useChatTranscript>;
  /** A turn to scroll to, from a search. See `found` in `Chats`. */
  find: { turnId: number; at: number } | null;
}) {
  const seen = usePostChatSeen();
  const localRow = useChatRow(chatId);
  // The lists drop moved rows, so a chat with no live copy anywhere is found through the pointer map.
  const pointer = useAllChats().moved.get(chatId);
  const movedTo = summary?.moved_to ?? localRow?.moved_to ?? pointer ?? null;
  const pickedUp = useIdeConversation(summary?.ide_session_id ?? null);
  const markedSeen = useRef(false);
  const { box, follows, noteScroll, keepUp } = useFollowsItsEnd();
  const zoom = useChatZoom();
  /**
   * A question from the transcript, on its way into the box.
   *
   * Held here because the transcript and the composer are siblings. The stamp matters: putting
   * the SAME question back twice leaves the text unchanged, so an effect keyed on text would fire once.
   */
  const [reuse, setReuse] = useState<{ text: string; at: number } | null>(null);
  // Stable, because it is handed to every turn and `TurnBlock` is memoised.
  const reuseQuestion = useCallback((text: string) => setReuse({ text, at: Date.now() }), []);
  /**
   * Whether the project picker is open. Held here because two siblings open it: the line that
   * stands in for a missing project, and the composer when somebody speaks before choosing one.
   */
  const [picking, setPicking] = useState(false);
  const projectRead = useChatProject(chatId).data;
  /**
   * Set when the daemon answered a slash command with `needs_project` while the last project read
   * still named a directory. The daemon is the authority, so the conversation is treated as unrooted
   * (the composer holds, `Project` offers the picker) without writing a guess into the cache; the
   * read is invalidated instead. Any later, different read of the project, or a project chosen in
   * the picker, supersedes it.
   */
  const [refusedRoot, setRefusedRoot] = useState(false);
  useEffect(() => setRefusedRoot(false), [projectRead]);
  // No project yet: the middle of the window is the question of where it runs (`NoProject`), and
  // "nothing has been said yet" under it would be a second, lesser sentence about the same void.
  const unrooted = projectRead?.cwd === null || refusedRoot;

  // Once per chat opened, after the transcript has loaded — not on every poll
  // tick that follows. `markedSeen` is fresh per mount, and `ChatDetail` is
  // keyed on `chatId` by its caller, so opening a different conversation is a
  // fresh mount and a fresh chance to mark it.
  useEffect(() => {
    if (transcript.data !== undefined && !markedSeen.current) {
      markedSeen.current = true;
      seen.mutate(chatId);
    }
  }, [transcript.data, chatId, seen]);

  // Keyed on the whole of `transcript.data`, not a turn count: an answer replacing "thinking…" or
  // a new waiting question grows the page without adding a row. Running every poll is free.
  // A layout effect, so the box moves before paint (a passive effect painted the top first). The
  // first time the transcript is there, a saved position away from the end is restored instead.
  const restored = useRef(false);
  useLayoutEffect(() => {
    if (!restored.current && transcript.data !== undefined) {
      restored.current = true;
      const kept = readScroll(chatId);
      if (kept !== null && kept > 0 && box.current !== null) {
        follows.current = false;
        box.current.scrollTop = kept;
        return;
      }
    }
    keepUp();
  }, [keepUp, chatId, transcript.data, box, follows]);

  const stale = transcript.isError && transcript.data !== undefined;

  if (movedTo !== null) return <MovedChat chatId={chatId} destination={movedTo} />;

  return (
    /* No frame and no title. The tab above already names the conversation — a panel captioned
       "Conversation" around a conversation was a label for a thing nobody was confused about, plus
       a border down both sides of the reading. */
    <section className="chats-detail-inner">
      <ConversationHead chatId={chatId} />

      {/* Everything that is a RECORD of the conversation scrolls; the header above and the box
          below do not. One scrollbar used to move all three, so reading the middle of a long
          transcript took the title, the model and the place you type off the screen together. */}
      <div
        className={`chats-scroll ${zoom}`}
        ref={box}
        onScroll={() => {
          noteScroll();
          // 0 stands for "at the end", which is where every conversation opens anyway.
          saveScroll(chatId, follows.current ? 0 : (box.current?.scrollTop ?? 0));
        }}
      >
        <Project
          chatId={chatId}
          picking={picking}
          onPicking={setPicking}
          refused={refusedRoot}
          onRooted={() => setRefusedRoot(false)}
        />

        {stale && <StaleNote dataUpdatedAt={transcript.dataUpdatedAt} />}

        {summary !== undefined && summary.ide_session_id !== null && (
          <PickedUp
            view={pickedUp}
            handed={transcript.data?.handed ?? []}
            already
          />
        )}

        {transcript.isError && transcript.data === undefined && (
          <TranscriptError error={transcript.error} />
        )}
        {!transcript.isError && transcript.data === undefined && (
          <Skeleton
            label="Reading the conversation"
            variant="cards"
            count={3}
            gridClassName="chats-turns"
            height="5rem"
          />
        )}
        {transcript.data !== undefined &&
          !(unrooted && transcript.data.turns.length === 0 && transcript.data.notices.length === 0) && (
          <Transcript
            turns={transcript.data.turns}
            notices={transcript.data.notices}
            precededBy={(pickedUp.data?.said ?? []).length > 0}
            chatId={chatId}
            more={transcript.data.more}
            find={find}
            follows={follows}
            keepUp={keepUp}
            onReuse={reuseQuestion}
          />
        )}
        {/* Below the transcript and above the box, which is where these words are in time: said
            after everything above them, and not yet said at all. */}
        <ParallelHint chatId={chatId} turns={transcript.data?.turns} />
        <UntrustedNotice chatId={chatId} firstCall={transcript.data?.untrusted_first_call} />
        {/* Above what is waiting to be said, because this is what everything else is waiting ON:
            a turn is held while a question stands, and the queue behind it cannot move until it is
            answered. */}
        <Asking asks={transcript.data?.asks ?? []} chatId={chatId} />
        <Waiting queued={transcript.data?.queued ?? []} chatId={chatId} />
      </div>

      <Composer
        chatId={chatId}
        chat={summary}
        reuse={reuse}
        onNeedsProject={() => setPicking(true)}
        refusedRoot={refusedRoot}
        onRefusedRoot={() => setRefusedRoot(true)}
        runningTurn={
          (transcript.data?.turns ?? []).find((t) => turnIsLive(t.status))?.id ?? null
        }
        chips={
          <ChatChips
            chatId={chatId}
            turns={transcript.data?.turns}
            chatTitle={summary?.title ?? "Conversation"}
          />
        }
      />
    </section>
  );
}

function MovedChat({ chatId, destination }: { chatId: string; destination: string }) {
  const navigate = useNavigate();
  const machines = useMachines();
  let stored = { id: destination, name: destination };
  try {
    const parsed = JSON.parse(destination) as { id?: unknown; name?: unknown };
    const { id, name } = parsed;
    if (typeof id === "string" && typeof name === "string") stored = { id, name };
  } catch {
    // Older origins stored the display value directly.
  }
  // The stored id is the destination's stable machine id; the alias and name matches cover
  // pointers written before that id existed.
  const target =
    machines.find((machine) => machine.machine_id !== undefined && machine.machine_id === stored.id) ??
    machines.find((machine) => machine.id === stored.id || machine.name === stored.name);
  return (
    <section className="chats-detail-inner">
      <ErrorNote>
        This chat was moved to {stored.name} and is read-only here.
      </ErrorNote>
      {target !== undefined && <Button
        variant="approve"
        onClick={() => {
          rememberChatMachine([chatId], target.id);
          void navigate({ to: `/chats/${chatId}` });
        }}
      >
        Open on the destination
      </Button>}
    </section>
  );
}

/** Morning, afternoon or evening, as a pure function so it can be asserted without a clock. */
export function greetingFor(hour: number): string {
  if (hour < 5) return "Still up";
  if (hour < 12) return "Good morning";
  if (hour < 19) return "Good afternoon";
  return "Good evening";
}

/**
 * The front door: nothing open, so the page IS the box.
 *
 * Opens on the box rather than a model choice; cloud answers unless told otherwise, matching the
 * daemon's default.
 */
function NothingOpen() {
  const navigate = useNavigate();
  const start = useStartConversation();
  const [machine, setMachine] = useNewWorkMachine();
  // #19: opening a conversation bills a turn, so a second press while the first POST is in flight
  // joins it instead of opening a twin. `start` takes no idempotency key, hence the guard alone.
  const opening = useGuardedAction((_intent, vars: Parameters<typeof start.mutateAsync>[0]) =>
    start.mutateAsync(vars).then(
      (opened) => {
        holdMessage(opened.chat_id, { text: vars.text, images: vars.images }, MAX_PICTURES);
        void navigate({ to: `/chats/${opened.chat_id}` });
      },
      // The refusal is drawn from `start.error` below.
      () => undefined,
    ),
  );

  return (
    <div className="chats-front">
      <div className="chats-front-inner">
        <div className="chats-front-head">
          <h2 className="chats-front-greeting">
            {greetingFor(new Date().getHours())}
          </h2>
          <Tip
            name="About conversations"
            tip="Every turn is a billed run. Nothing here is ever quietly deleted: ending a conversation only archives it, and every turn it ever had stays readable."
          />
        </div>
        <MachinePicker value={machine} onChange={setMachine} />
        <StartBox
          pending={start.isPending || opening.pending}
          onSay={(model, effort, mode, text, images) =>
            void opening.run({
              machine,
              model: model ?? undefined,
              effort: effort ?? undefined,
              permissionMode: mode,
              text,
              images,
              // A conversation opened here has no project, and does not start until it has one:
              // the words wait in the new conversation, which opens its project picker.
              holdFirstMessage: true,
            })
          }
        />
        {start.isError && <CreateRefusal error={start.error} />}
      </div>
    </div>
  );
}

/**
 * The box on the front door.
 *
 * Not the `Composer` (which reaches into an open conversation), but it offers the same slash
 * commands: personal and plugin ones do not need a conversation to exist.
 *
 * `@` cannot work here: it names files in the conversation's folder, and there is none until one is
 * opened. It says so in one line, since a list that never appears reads as a broken feature.
 *
 * Model and effort are held as state and written when the conversation is opened.
 */
function StartBox({
  pending,
  onSay,
  placeholder = "Say something…",
  noFolderNote = "No folder yet",
  tools = false,
}: {
  pending: boolean;
  onSay: (
    model: string | null,
    effort: string | null,
    mode: PermissionMode,
    text: string,
    images: Attachment[],
  ) => void;
  /** What the empty box invites. The front door says one thing; a conversation being carried on
      from the editor says another, and both are the same gesture. */
  placeholder?: string;
  /* `standing` was here — `front` for the middle of an empty page and `thread` for the
     foot of a conversation — and the only thing it decided was whether the box got a
     `--shadow-md`. Nothing else on the front door floats, so the shadow went and the
     prop with it: one box, one frame, wherever it stands. */
  /** What to say when an `@` cannot be answered here. See the call in `EditorDetail`. */
  noFolderNote?: string;
  /**
   * Whether the conversation this opens would get `Bash`, `Read` and `Write`.
   *
   * Passed in because the two doors know different things: an editor session carries the answer,
   * the front door has no directory to ask about. Absent means no, which greys the three rungs
   * about what a hook lets through and leaves `Plan` and `Auto`.
   */
  tools?: boolean;
}) {
  const [text, setText] = useState("");
  const [caret, setCaret] = useState(0);
  const [dismissed, setDismissed] = useState<string | null>(null);
  const [highlight, setHighlight] = useState(0);
  const [model, setModel] = useState<string | null>(null);
  const [effort, setEffort] = useState<string | null>(null);
  // The same two answers the menu and the dial read (one cache entry each), so a pick can be
  // checked against its own row before an effort chosen for another model travels with it.
  const frontCatalogue = useAssistantModels(undefined, "chat");
  const frontGroups = useModelGroups(undefined).data?.groups;
  const pickModel = (next: string | null) => {
    setModel(next);
    if (next === null || effort === null) return;
    // A row not known yet keeps today's behaviour; a known row without the level drops it.
    if (rowLacksEffort(next, effort, frontGroups, frontCatalogue.data?.choices)) setEffort(null);
  };
  const [mode, setMode] = useState<PermissionMode>("auto");
  const [attached, setAttached] = useState<Attachment[]>([]);
  const [attachError, setAttachError] = useState<string | null>(null);
  const box = useRef<HTMLTextAreaElement | null>(null);
  const sayable = text.trim() !== "" && !pending;

  const dictation = useDictationInto(text, setText, setCaret, box);

  const command = commandAt(text, caret);
  const mention = mentionAt(text, caret);
  const live = (at: { query: string } | null) =>
    at !== null && at.query !== dismissed ? at.query : null;
  const commands = useCommands(live(command));

  const choices: Choice[] =
    live(command) === null
      ? []
      : (commands.data?.commands ?? []).map((hit: Command) => ({
          key: hit.name,
          primary: `/${hit.name}${hit.hint === null ? "" : ` ${hit.hint}`}`,
          secondary: hit.description ?? hit.source,
          chosen: () => {
            const written = withCommand(text, command!, hit.name);
            setText(written.text);
            setDismissed(null);
            setHighlight(0);
            // The caret is the whole state this list reads from, and only the element can move it.
            // Next frame, because React has not rendered the new value yet at this point.
            requestAnimationFrame(() => {
              box.current?.focus();
              box.current?.setSelectionRange(written.caret, written.caret);
              setCaret(written.caret);
            });
          },
        }));

  // The one gesture with something to say and nothing to list. A conversation has no folder until
  // it is opened, so there are no names to complete — said out loud, because a list that silently
  // never appears reads as a broken feature rather than as an answered question.
  const noFolderYet = command === null && live(mention) !== null;

  const attach = async (files: FileList | File[] | null) => {
    const pictures = Array.from(files ?? []).filter(isPicture);
    if (pictures.length === 0) return;
    try {
      const read = await Promise.all(pictures.map(attachmentFrom));
      setAttachError(null);
      setAttached((was) => [...was, ...read].slice(0, MAX_PICTURES));
    } catch (error) {
      setAttachError(error instanceof Error ? error.message : "could not read the picture");
    }
  };

  // See the same function in `Composer`: the "+" menu's way of typing an `@`.
  const mentionHere = () => {
    const at = box.current?.selectionStart ?? text.length;
    const lead = at > 0 && !/\s/.test(text[at - 1]) ? " " : "";
    const next = `${text.slice(0, at)}${lead}@${text.slice(at)}`;
    const place = at + lead.length + 1;
    setText(next);
    setDismissed(null);
    requestAnimationFrame(() => {
      box.current?.focus();
      box.current?.setSelectionRange(place, place);
      setCaret(place);
    });
  };

  const say = () => {
    if (!sayable) return;
    onSay(model, effort, mode, text.trim(), attached);
  };

  return (
    <>
      {noFolderYet && <Quiet compact says={noFolderNote} />}
      {choices.length > 0 && (
        <Choices
          label="Commands to run"
          choices={choices}
          highlight={highlight}
          truncated={false}
        />
      )}
      <form
        /* One class in both places now. `.chats-front-box` existed only to add a
           `--shadow-md` on the front door, and nothing else on that page floats — the box
           IS the page there, not a dialog standing on it. */
        className="chats-composer-box"
        onSubmit={(event) => {
          event.preventDefault();
          say();
        }}
      >
        {attached.length > 0 && (
          <ul className="chats-attached" aria-label="Attached pictures">
            {attached.map((picture, index) => (
              <li
                key={`start-attached-${index}`}
                className="chats-attached-item"
              >
                <Image
                  className="chats-attached-thumb"
                  alt={`attached picture ${index + 1}`}
                  src={`data:${picture.media_type};base64,${picture.data}`}
                  width={64}
                  height={64}
                />
                <button
                  type="button"
                  className="chats-attached-drop hit-area"
                  aria-label={`Remove attached picture ${index + 1}`}
                  onClick={() =>
                    setAttached((was) => was.filter((_, at) => at !== index))
                  }
                >
                  <X className="chats-tool-icon" aria-hidden="true" />
                </button>
              </li>
            ))}
          </ul>
        )}
        {/* The same one-line arrangement the conversation's own composer uses, and for the same
            reason: the microphone belongs on the line being written on, not in the row of settings
            about the message. `.chats-composer-line` keeps the button at the top as the box grows. */}
        <div className="chats-composer-line">
          <textarea
            className="chats-composer-text"
            aria-label="Message"
            placeholder={placeholder}
            ref={box}
            rows={1}
            value={text}
            onPaste={(event) => {
              const pictures = Array.from(event.clipboardData.files).filter(
                isPicture,
              );
              if (pictures.length === 0) return;
              event.preventDefault();
              void attach(pictures);
            }}
            onChange={(event) => {
              setText(event.target.value);
              setCaret(event.target.selectionStart);
              setDismissed(null);
              setHighlight(0);
            }}
            // The caret moves without the text changing — arrows, a click, Home — and what is being
            // typed is read from where it IS.
            onSelect={(event) => setCaret(event.currentTarget.selectionStart)}
            onKeyDown={(event) => {
              // The Enter that commits a candidate in an input method is not the person sending.
              if (event.nativeEvent.isComposing) return;
              if (listTookTheKey(event, choices, highlight, setHighlight)) return;
              if ((choices.length > 0 || noFolderYet) && event.key === "Escape") {
                event.preventDefault();
                setDismissed(live(command) ?? live(mention));
                return;
              }
              if (event.key !== "Enter" || event.shiftKey) return;
              event.preventDefault();
              say();
            }}
          />
          <DictateToggle dictation={dictation} />
        </div>
        <div className="chats-composer-actions">
          <PlusMenu
            chatId={null}
            onPictures={(files) => void attach(files)}
            onText={(context) =>
              setText((was) => (was === "" ? context : `${was}\n${context}`))
            }
            onMention={mentionHere}
          />
          {/* Held as state, not written anywhere: there is no conversation to write it to until the
            first message opens one, and it travels with that message. */}
          <ModelMenu model={model} disabled={pending} onPick={pickModel} newChat />
          <EffortSlider
            newChat
            model={model}
            effort={effort}
            disabled={pending}
            onPick={setEffort}
          />
          <span className="chats-composer-gap" />
          {/* The one word about the microphone, on a row that exists at this height whether it
              says anything or not. It was a paragraph under the box until 2026-09-20, and under
              the box is under a composer pinned to the foot of a conversation: every "nothing was
              heard" pushed the transcript up a line and the next press pulled it back down. It
              shrinks rather than grows, with the whole sentence on `title`. */}
          {dictation.trouble !== null && (
            <span className="chats-dictation-trouble" title={dictation.trouble}>
              {dictation.trouble}
            </span>
          )}
          {/* Here and not only in the conversation's own composer, which is where it went first and
              was the wrong half of the app: a session carried on from the editor is not a chat
              until its first message opens one, so until now the only way to reach a rung was to
              send a message on `auto` and change it afterwards -- which is exactly one message too
              late for the rung anybody reaches for. It travels on the opening call for the reason
              the model does, and is written into the row rather than after it for a reason the
              model does not have: see `chats::create_on`. */}
          <PermissionPicker
            mode={mode}
            onPick={setMode}
            tools={tools}
            barred={
              tools
                ? ""
                : "not until this conversation has a folder with the classifier hook wired"
            }
            disabled={pending}
          />
          <button
            type="submit"
            className="chats-send"
            aria-label={pending ? "Opening the conversation" : "Send"}
            disabled={!sayable}
          >
            <ArrowUp className="chats-send-icon" aria-hidden="true" />
          </button>
        </div>
        {attachError !== null && (
          <Quiet compact announce says={attachError} />
        )}
      </form>
    </>
  );
}

/**
 * Dictation, wired into whichever box is being typed in.
 *
 * One copy for both boxes (front door and open conversation), since the appending is not the
 * obvious `setText(was + said)`.
 *
 * Appended after what was typed, with a separating space only where there is none, and the caret
 * moved to the end so the next word does not land mid-text.
 *
 * **The microphone owns a span of the box, and revises it.** Progressive dictation repeats the same
 * sentence as the transcriber hears more, so every revision but the first REPLACES the last
 * (`lib/provisional.ts`). The span closes when the sentence does.
 *
 * **What the person does to the box wins.** The span is honoured only while the box still holds
 * exactly what the microphone last left; any other edit (typing, deleting, sending) makes the next
 * revision open a fresh span at the end. Checked, not signalled from `onChange`, so the rule lives
 * in one place.
 */
function useDictationInto(
  text: string,
  setText: Dispatch<SetStateAction<string>>,
  setCaret: Dispatch<SetStateAction<number>>,
  box: RefObject<HTMLTextAreaElement | null>,
): DictationView {
  /* The box's current text, and the microphone's span of it. Refs because a revision may land
     between two renders — a draft resolves right behind the final it was waiting on — and the state
     React would hand back is the one from before the last revision. Kept level with the state on
     every render, which is what makes a keystroke visible here. */
  const textRef = useRef(text);
  const regionRef = useRef<Provisional | null>(null);
  /** The last thing the microphone wrote, whole. A box that no longer matches it is not ours. */
  const wroteRef = useRef<string | null>(null);
  textRef.current = text;

  return useDictation((said, final) => {
    const was = textRef.current;
    const next = revise(was, wroteRef.current === was ? regionRef.current : null, said);
    textRef.current = next.text;
    regionRef.current = final ? null : next.region;
    wroteRef.current = next.text;
    setText(next.text);
    setCaret(next.caret);
    queueMicrotask(() => {
      const field = box.current;
      if (field === null) return;
      field.focus();
      field.setSelectionRange(next.caret, next.caret);
    });
  });
}

/**
 * Speaking into the box instead of typing into it.
 *
 * **Not a spoken conversation** (that one sends the heard sentence as a turn and plays the answer;
 * it lives on the Voice page). This produces TEXT and stops, in both boxes on this page.
 *
 * Why: on the front door the first sentence CREATES the conversation, and one opened on a misheard
 * sentence is a billed row that can be archived but never deleted; in an open chat a misheard
 * sentence is a wasted turn. Transcription errs often enough that correction must be possible, so
 * what lands is a draft with the caret after it.
 */
function DictateToggle({ dictation }: { dictation: DictationView }) {
  const listening = dictation.phase === "listening";
  const writing = dictation.phase === "transcribing";

  return (
    <button
      type="button"
      className={listening ? "chats-handsfree chats-handsfree-on" : "chats-handsfree"}
      aria-pressed={listening}
      /* A fixed name: `aria-pressed` carries the state, and a name that also flips is announced as
         "Stop dictating, toggle button, pressed". */
      aria-label="Dictate"
      // Disabled only while the last sentence is being written down. Two recordings racing two
      // transcripts into one box is the state this forecloses.
      disabled={writing}
      title={
        listening
          ? "stop, and write down what was said"
          : "say it instead of typing it. The words land in the box for you to check before sending"
      }
      onClick={dictation.toggle}
    >
      {listening ? (
        <MicOff className="chats-tool-icon" aria-hidden="true" />
      ) : (
        <Mic className="chats-tool-icon" aria-hidden="true" />
      )}
      {listening && (
        <span className="chats-handsfree-phase" role="status">
          listening
        </span>
      )}
      {writing && (
        <span className="chats-handsfree-phase" role="status">
          writing it down
        </span>
      )}
    </button>
  );
}

/**
 * Where this conversation runs, and what that lets it do.
 *
 * Three states, each saying a different thing:
 *
 * - **no project** — it can talk and nothing else, and here is how to change that;
 * - **a project with no wired hook** — it has a tree and still cannot touch it, and here is the one
 *   press that fixes it;
 * - **both** — a quiet line naming the folder, so pressing the button leaves visible proof rather
 *   than silence.
 *
 * Read on demand, not polled: both changes are mutations in this window.
 */
/**
 * What this conversation is, in one quiet line, and everything else behind a menu.
 *
 * The line carries only what is consulted constantly: the directory, which model answers, and
 * plan-only mode. Plan-only appears only while on; the normal state says nothing.
 *
 * **Archive is inside the menu but is not a menu item, and that is not an oversight.** Archiving is
 * reversible, so it is a delayed commit with an Undo window (`useUndoable`), and the toast is held
 * by `ChatMenu` because the menu content unmounts when it closes.
 */
function ChatMenu({ chatId }: { chatId: string }) {
  const project = useChatProject(chatId);
  const cwd = project.data?.cwd ?? null;
  // Held HERE and not inside `ChatHelpers`, because a dialog rendered inside `DropdownMenuContent`
  // unmounts the moment the menu closes — which the menu does on the very click that opens it. The
  // item lives in the menu; the dialog is its sibling.
  const [helpers, setHelpers] = useState(false);
  const [instructions, setInstructions] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const [moving, setMoving] = useState(false);
  const row = useChatRow(chatId);
  const helperCount = row?.agents.length ?? 0;
  const instructed = (row?.system_prompt ?? "") !== "";
  // #5: archiving is reversible (every turn stays readable, `useRestoreChat` brings it back), so the
  // hold-to-confirm is gone: the press opens an Undo window and the DELETE goes out when it closes.
  // The toast lives here, outside the menu, because the menu content unmounts when it closes.
  const [menuOpen, setMenuOpen] = useState(false);
  const archive = useArchiveChat();
  const navigate = useNavigate();
  const undoable = useUndoable();
  const archiveNow = () => {
    setMenuOpen(false);
    undoable.run({
      message: "Archived this conversation",
      commit: () =>
        archive.mutateAsync(chatId).then(
          () => void navigate({ to: "/chats" }),
          () => undefined,
        ),
    });
  };

  return (
    /* No line of its own any more. What this component used to carry beside the `⋯` — the
       directory — is the page header's headline now (`ChatWhere`), which is where "one
       derived sentence about the subject" belongs on every other page in the app. What is
       left here is the menu and the two dialogs it opens. */
    <>
      <DropdownMenu open={menuOpen} onOpenChange={setMenuOpen}>
        <DropdownMenuTrigger
          className="chats-meta-more"
          aria-label="Conversation settings"
        >
          {/* The icon, not a `⋯` typed into the line. A horizontal-ellipsis character is
              punctuation: it sits on the text baseline, it takes the line's own size, and it
              cannot be centred in a button without fighting the font. */}
          <MoreHorizontal className="chats-meta-more-icon" aria-hidden="true" />
        </DropdownMenuTrigger>
        {/* One thing left in it, and it is the one thing that must not be a menu ITEM: see
            `ArchiveControl`, whose two-click interlock a menu item would collapse. */}
        <DropdownMenuContent align="end" className="chats-meta-menu">
          {/* Settings, not gestures. The model and the effort sit in the box because they are
              changed while writing the message they govern; these three are decided once and left
              alone, so they belong behind the ⋯ rather than in a row you look at all day. */}
          {/* The name was a click on the page's heading; with the header gone it is asked for
              here, beside the conversation's other settings. A dialog for `ChatHelpers`' reason:
              a field inside a menu closes the menu on the first keystroke. */}
          <DropdownMenuLabel>This conversation</DropdownMenuLabel>
          <DropdownMenuItem onSelect={() => setRenaming(true)}>Rename</DropdownMenuItem>
          {/* Written rather than picked, and for the same reason a dialog. */}
          <DropdownMenuItem onSelect={() => setInstructions(true)}>
            Standing instructions
            <span className="chats-tool-why">
              {instructed ? "set" : "none"}
            </span>
          </DropdownMenuItem>
          {/* A menu ITEM and not a submenu: helpers are written, not picked. Three text fields and
              two selects do not fit in a menu — and a Radix menu closes on the first keystroke that
              looks like typeahead, which is every keystroke. */}
          <DropdownMenuItem onSelect={() => setHelpers(true)}>
            Helpers
            <span className="chats-tool-why">
              {helperCount === 0 ? "none" : `${helperCount}`}
            </span>
          </DropdownMenuItem>
          <DropdownMenuItem onSelect={() => setMoving(true)}>Move chat</DropdownMenuItem>
          <DropdownMenuSeparator />
          {/* Folders and the web live here and nowhere else: the "+" menu only adds to a message. */}
          <DropdownMenuLabel>Limits and access</DropdownMenuLabel>
          <ChatReach chatId={chatId} />
          <ChatCeiling chatId={chatId} />
          <ChatFallback chatId={chatId} />
          <ChatDenials chatId={chatId} />
          <McpMenuItems chatId={chatId} />
          <DropdownMenuSeparator />
          <DropdownMenuLabel>Context</DropdownMenuLabel>
          {/* The way back to a terminal, moved in here from the top of the transcript. It is
              a fact about this conversation that never changes and is wanted about twice in
              its life, and it was a line of mono text above every reading of every chat that
              has a folder — which is nearly all of them. Content and not an item: there is
              nothing to select, and a menu item would close the menu on the click that
              selects the command to copy it. */}
          {cwd !== null && project.data?.session != null && (
            <CarryOn cwd={cwd} session={project.data.session} />
          )}
          {/* Content and not items, like `ArchiveControl` below: the stronger of the two is a
              `ConfirmButton`, whose two-click interlock a menu item would collapse into one. */}
          <ContextControls chatId={chatId} />
          <AutoCompactSwitch chatId={chatId} />
          <DropdownMenuSeparator />
          {/* The one thing that must not be a menu ITEM: see `ArchiveControl`, whose two-click
              interlock a menu item would collapse. */}
          <ArchiveControl onArchive={archiveNow} />
        </DropdownMenuContent>
      </DropdownMenu>

      <ChatHelpers chatId={chatId} open={helpers} onOpenChange={setHelpers} />
      <ChatRename
        chatId={chatId}
        title={row?.title ?? null}
        open={renaming}
        onOpenChange={setRenaming}
      />
      <ChatInstructions
        chatId={chatId}
        open={instructions}
        onOpenChange={setInstructions}
      />
      <MoveChatDialog chatId={chatId} open={moving} onOpenChange={setMoving} />
      {archive.isError && <ArchiveRefusal error={archive.error} />}
      {undoable.toast}
    </>
  );
}

function Project({
  chatId,
  picking,
  onPicking,
  refused = false,
  onRooted,
}: {
  chatId: string;
  picking: boolean;
  onPicking: (open: boolean) => void;
  /** The daemon refused a command for want of a directory: offer the picker whatever was read. */
  refused?: boolean;
  /** A project was chosen in the picker. */
  onRooted?: () => void;
}) {
  const project = useChatProject(chatId);

  // Nothing at all until it is known. A conversation is not "without a project" because the answer
  // has not arrived yet, and a note that appears and then retracts itself is worse than a late one.
  if (project.data === undefined) return null;
  const { tools, workflow_missing } = project.data;
  const cwd = refused ? null : project.data.cwd;

  return (
    <>
      {/* Only the states that need saying. The settled one — a directory, with tools
          wired — is named by `ChatMeta`'s quiet line instead of by a sentence of its
          own, because "exceptions dominate, the normal disappears" and a conversation
          that is set up correctly is the normal case. */}
      {cwd === null && (
        <NoProject chatId={chatId} picking={picking} onPicking={onPicking} onRooted={onRooted} />
      )}
      {cwd !== null && <ChangeProject chatId={chatId} picking={picking} onPicking={onPicking} />}
      {cwd !== null && workflow_missing === true && (
        <WorkflowMissing chatId={chatId} cwd={cwd} tools={tools} />
      )}
      {cwd !== null && !tools && workflow_missing !== true && (
        <ProjectWithoutTools chatId={chatId} cwd={cwd} />
      )}
      {/* `CarryOn` was here, above every transcript. It is behind the `⋯` now — see
          `ChatMeta`. What is left in this block is the two states that need SAYING, which
          is what it was always for. */}
    </>
  );
}

/**
 * The project picker over a conversation that already has a directory: opened by `/project`, and
 * closed once a project is chosen. `NoProject` owns the same dialog for the unrooted case.
 */
const REMOTE_PROJECT_NOTE =
  "Runs on another machine: change its project there.";

export function ChangeProject({
  chatId,
  picking,
  onPicking,
}: {
  chatId: string;
  picking: boolean;
  onPicking: (open: boolean) => void;
}) {
  const point = useSetChatProject(chatId);
  const remote = useChatMachine(chatId) !== "here";
  // A folder path from this machine means nothing on another one, so the change is not offered.
  if (remote) {
    return picking ? (
      <p className="chats-unrooted-why" role="status">
        {REMOTE_PROJECT_NOTE}{" "}
        <Button type="button" variant="ghost" onClick={() => onPicking(false)}>
          Close
        </Button>
      </p>
    ) : null;
  }
  return (
    <ProjectPicker
      open={picking}
      onOpenChange={onPicking}
      pending={point.isPending}
      holding={false}
      onChoose={(cwd) => {
        if (point.isPending) return;
        point.mutate(cwd, { onSuccess: () => onPicking(false) });
      }}
      refusal={point.isError ? <ProjectRefusal error={point.error} /> : undefined}
    />
  );
}

/**
 * The six rungs, ordered from least to most that happens unasked.
 *
 * `dont_ask` sits BESIDE `auto`, not above it: it allows precisely what `auto` allows (same
 * classifier, same rules) and refuses the remainder instead of asking, so higher would read as a
 * wider permission than it is.
 *
 * `needsTools` marks the rungs a conversation with no tools cannot stand on. `plan` is a CLI launch
 * flag and `auto` is the neutral default; the other four are about what the hook lets through, and
 * with no `Bash`, `Read` or `Write` they have nothing to be about. That includes `dont_ask`, whose
 * flag is easy to get wrong: choosing it is choosing what the hook does with a refusal.
 */
const PERMISSION_RUNGS: {
  mode: PermissionMode;
  label: string;
  why: string;
  needsTools: boolean;
}[] = [
  {
    mode: "manual",
    label: "Manual",
    why: "asks before every edit and every command that changes something",
    needsTools: true,
  },
  {
    mode: "accept_edits",
    label: "Edit automatically",
    why: "edits without asking, and asks about everything else",
    needsTools: true,
  },
  {
    mode: "plan",
    label: "Plan",
    why: "answers with a plan: it may still write the plan down",
    needsTools: false,
  },
  {
    mode: "auto",
    label: "Auto",
    why: "runs what the rules recognise; a local judge may answer for the rest",
    needsTools: false,
  },
  {
    mode: "dont_ask",
    label: "Never ask",
    why: "runs what auto runs, and refuses the rest instead of asking",
    needsTools: true,
  },
  {
    mode: "bypass",
    label: "Bypass permissions",
    why: "asks about nothing except a delete inside the project",
    needsTools: true,
  },
];

/**
 * What this conversation may do without being asked.
 *
 * The CLI has a whole ladder of modes; this is set on the conversation, not per message ("plan
 * this", read it, then "go").
 *
 * **`plan` is not "changes nothing".** A planning turn still reaches for tools (`Glob`, `Read`, and
 * a `Write` that RAN, seen by the daemon's gate): it writes its own plan as a document in the
 * working directory but does not do the work. The line says so rather than promise more.
 *
 * **The menu opens whatever the conversation can reach.** Greying the whole control would leave no
 * way to learn why; rows that cannot be chosen say which of two reasons applies.
 */
function PermissionPicker({
  mode,
  onPick,
  tools,
  barred,
  disabled,
  open,
  onOpenChange,
}: {
  mode: PermissionMode;
  onPick: (mode: PermissionMode) => void;
  /** Whether this conversation's turns get `Bash`, `Read` and `Write` at all. */
  tools: boolean;
  /** What to say on the rungs `tools` puts out of reach. */
  barred: string;
  disabled: boolean;
  /** Controlled open state, for a slash command that opens the menu; omitted, the menu is its own. */
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}) {
  const shown =
    PERMISSION_RUNGS.find((rung) => rung.mode === mode)?.label ?? "Auto";

  return (
    <DropdownMenu open={open} onOpenChange={onOpenChange}>
      <DropdownMenuTrigger
        className="chats-tool chats-tool-mode"
        /* Only the exceptions carry a mode: "the exceptions dominate, the normal disappears". The
           stylesheet raises them above the faint ground the other triggers share. */
        data-mode={mode === "bypass" || mode === "dont_ask" || mode === "plan" ? mode : undefined}
        /* Spelled out: the visible text is a mode's NAME, and a control whose whole accessible name
           is "Manual" announces a fact rather than something you can press. */
        aria-label={`Permissions: ${shown}. Change what this conversation may do without asking`}
        disabled={disabled}
      >
        {shown}
        <ChevronDown className="chats-tool-caret" aria-hidden="true" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="chats-meta-menu">
        <DropdownMenuLabel>What it may do without asking</DropdownMenuLabel>
        {/* Says when a pick lands: a rung is re-read on the running turn, Plan is fixed when the
            turn starts. Without the line, picking Plan mid-turn looks like it did nothing. */}
        <DropdownMenuLabel
          className="chats-permission-why pt-0 font-normal"
          title="Applies to the running turn at once. Plan only from the next message."
        >
          When it applies
        </DropdownMenuLabel>
        <DropdownMenuRadioGroup
          value={mode}
          onValueChange={(picked) => onPick(picked as PermissionMode)}
        >
          {PERMISSION_RUNGS.map((rung) => {
            const unreachable = rung.needsTools && !tools;
            return (
              <DropdownMenuRadioItem
                className="chats-permission-item"
                key={rung.mode}
                value={rung.mode}
                disabled={unreachable}
              >
                <span className="chats-permission-name">{rung.label}</span>
                <span className="chats-permission-why">
                  {unreachable ? barred : rung.why}
                </span>
              </DropdownMenuRadioItem>
            );
          })}
        </DropdownMenuRadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/**
 * The rung of a conversation that EXISTS, read from the daemon and written back to it.
 *
 * Split from the picker above because an editor session is not a chat until its first message, so
 * its rung is local state on the way into `POST /assistant/chats` rather than a PATCH; this avoids
 * a fake `chatId` at the front door.
 */
function PermissionMenu({
  chatId,
  open,
  onOpenChange,
}: {
  chatId: string;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}) {
  const project = useChatProject(chatId);
  const set = useSetPermissionMode(chatId);
  /* Two different absences, and only one of them is actionable — which is why `cwd` travels beside
     `tools` at all. */
  const barred =
    project.data === undefined
      ? "not until this conversation's project has been read"
      : project.data.cwd == null
        ? "this conversation has no project directory"
        : "the classifier hook is not wired in this project";

  /* Never disabled whole, not even while the project read is on the wire: a trigger that ignores
     the first press on a freshly opened conversation reads as a broken control. Until the read
     lands the rungs that need tools are held back with a line that says why (`barred` above), and
     the two that mean something anyway are a pick like any other — `useSetPermissionMode` cancels
     the read in flight, so a late answer cannot put the old rung back. */
  return (
    <PermissionPicker
      mode={project.data?.permission_mode ?? "auto"}
      onPick={(picked) => set.mutate(picked)}
      tools={project.data?.tools ?? false}
      barred={barred}
      disabled={false}
      open={open}
      onOpenChange={onOpenChange}
    />
  );
}

/**
 * How to carry this conversation on at a terminal.
 *
 * The daemon runs the CLI with its own session id in the conversation's directory, and the CLI
 * keeps transcripts one folder per project, so `claude --resume <id>` from there continues it.
 *
 * Shown only where there is a directory to stand in and the daemon would still resume it; a rotated
 * conversation offers nothing rather than an id that leads nowhere.
 */
function CarryOn({ cwd, session }: { cwd: string; session: string }) {
  const command = `cd ${cwd} && claude --resume ${session}`;
  return (
    <div className="chats-project-carry">
      <p className="chats-project-carry-label">Continue in a terminal</p>
      <div className="chats-project-carry-line">
        <code className="chats-project-command" title={command}>
          {command}
        </code>
        <CopyButton value={command} label="the terminal command" spoken={false} />
      </div>
    </div>
  );
}

/**
 * A conversation with no project yet, which does not start until it has one.
 *
 * Without a working directory `tool_policy_for` answers `McpOnly` (no Bash, Read or Write), and the
 * first turn would open the session every later turn resumes, toolless. So the choice comes first:
 * `ProjectPicker` (in `Modal`) opens by itself, offers the NucleOS projects plus Root, and anything
 * said meanwhile is held by the composer and sent once the project is set. Dismissing it leaves
 * this one line, which reopens it.
 */
function NoProject({
  chatId,
  picking,
  onPicking,
  onRooted,
}: {
  chatId: string;
  picking: boolean;
  onPicking: (open: boolean) => void;
  onRooted?: () => void;
}) {
  const point = useSetChatProject(chatId);
  const held = useHeldMessage(chatId);
  const remote = useChatMachine(chatId) !== "here";

  // Once per opening of the conversation: `ChatDetail` is keyed on the chat, so this mount IS the
  // opening. Not on every render, or "Not now" would be answered by the dialog coming straight back.
  useEffect(() => {
    if (!remote) onPicking(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  if (remote) {
    return (
      <div className="chats-unrooted" role="status">
        <FolderOpen className="chats-unrooted-icon" strokeWidth={1.5} aria-hidden="true" />
        <p className="chats-unrooted-why">{REMOTE_PROJECT_NOTE}</p>
      </div>
    );
  }
  return (
    <>
      {/* The whole of an empty window, centred: the one question this conversation is waiting on,
          and the one way to answer it. The held message, if any, says only that it waits. */}
      <div className="chats-unrooted" role="status">
        <FolderOpen className="chats-unrooted-icon" strokeWidth={1.5} aria-hidden="true" />
        <p className="chats-unrooted-title">Choose where this conversation works</p>
        <Tip
          name="About choosing a project"
          tip={
            held === null
              ? "It runs inside a project folder. Nothing is sent until one is chosen."
              : "Your message is held, and goes out as soon as it has a project."
          }
        />
        <Button type="button" onClick={() => onPicking(true)}>
          Choose a project
        </Button>
      </div>
      <ProjectPicker
        open={picking}
        onOpenChange={onPicking}
        pending={point.isPending}
        holding={held !== null}
        onChoose={(cwd) => {
          if (point.isPending) return;
          point.mutate(cwd, {
            onSuccess: () => {
              onPicking(false);
              onRooted?.();
            },
          });
        }}
        refusal={point.isError ? <ProjectRefusal error={point.error} /> : undefined}
      />
    </>
  );
}

/**
 * A conversation that has a tree and still cannot touch it.
 *
 * The daemon grants tools on a directory whose classifier hook is wired, and a fresh worktree has
 * none — `.claude/` is not committed. Same words as the editor door's own warning, because it is the
 * same situation reached from the other side.
 */
function ProjectWithoutTools({ chatId, cwd }: { chatId: string; cwd: string }) {
  const wire = useWireChatTools(chatId);

  return (
    <div className="chats-project">
      <Callout tone="paused" role="status">
        this conversation is about {cwd}, which has no {DAEMON_NAME} hook. It can talk
        about the code but <b>cannot read or change any file</b>, and cannot run
        anything
      </Callout>
      <Button
        type="button"
        disabled={wire.isPending}
        onClick={() => wire.mutate()}
      >
        Give it the tools
      </Button>
      {wire.isError && <WireRefusal error={wire.error} cwd={cwd} />}
    </div>
  );
}

/**
 * A worktree the AI workflow was never copied into: no orchestrate skill, no phase agents, and —
 * because `.claude/` is not committed either — usually no tools. One confirmed act answers both.
 */
function WorkflowMissing({
  chatId,
  cwd,
  tools,
}: {
  chatId: string;
  cwd: string;
  tools: boolean;
}) {
  const seed = useSeedChatWorkflow(chatId);

  return (
    <div className="chats-project">
      <Callout tone="paused" role="status">
        this conversation is about {cwd}, a worktree the AI workflow was never
        copied into. It has no orchestrate skill and no phase agents
        {tools ? (
          ""
        ) : (
          <>
            , and it <b>cannot read or change any file</b> or run anything
          </>
        )}
      </Callout>
      <ConfirmButton
        label="Set up workflow"
        confirmLabel="Set up workflow: write the project's pinned workflow into this worktree, overwriting its copy"
        variant="ghost"
        disabled={seed.isPending}
        onConfirm={() => seed.mutate()}
      />
      {seed.isError && <SeedRefusal error={seed.error} />}
    </div>
  );
}

function SeedRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The worktree was left as it was
      </ErrorNote>
    );
  }
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        bad_request:
          "The background service wants an explicit confirmation before it writes anything",
        conflict:
          "this folder is not a worktree of a project with a pinned workflow. Nothing was written",
        not_found: "that conversation is no longer here",
      }}
    />
  );
}

function ProjectRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The conversation was left as it was
      </ErrorNote>
    );
  }
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        bad_request:
          "that folder does not exist on this machine. Choose another",
        conflict:
          "this conversation is answering. Wait for the turn to end, then move it",
        not_found: "that conversation is no longer here",
      }}
    />
  );
}

function TranscriptError({ error }: { error: unknown }) {
  if (isApiRefusal(error))
    return (
      <RefusalNote
        refusal={error}
        sentences={{ not_found: "this conversation is gone or archived" }}
      />
    );
  return (
    <ErrorNote>
      The {DAEMON_NAME} is not responding. Nothing is known about this conversation
    </ErrorNote>
  );
}

/* ----------------------------------------------------------------- title -- */

/**
 * The conversation's name, and the way to change it — a dialog opened from the `⋯`.
 *
 * The draft is seeded when the dialog opens, not at first render: the daemon can rename a
 * conversation itself, and a draft set at mount would write a stale name back. Seeded once per
 * opening, guarded by the ref for `ChatInstructions`' reason: the row behind it is polled.
 */
function ChatRename({
  chatId,
  title,
  open,
  onOpenChange,
}: {
  chatId: string;
  title: string | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [draft, setDraft] = useState("");
  // #2: the new name is written into the cached list at once and the dialog closes on the press;
  // a refusal puts the old name back and says so beside the control (this app has no toast system).
  const [failed, setFailed] = useState<unknown>(null);
  const patch = useOptimisticMutation<ChatSummary[], { chatId: string; title: string }>({
    queryKey: keys.chats.all,
    mutationFn: ({ chatId: id, title: next }) =>
      apiFetch<void>(`/assistant/chats/${encodeURIComponent(id)}`, {
        method: "PATCH",
        body: JSON.stringify({ title: next }),
      }),
    apply: (prev, v) =>
      prev?.map((row) => (row.chat_id === v.chatId ? { ...row, title: v.title } : row)) as ChatSummary[],
    onError: (error) => setFailed(error),
  });
  const auto = usePostChatTitle();

  const seeded = useRef(false);
  useEffect(() => {
    if (!open) {
      seeded.current = false;
      return;
    }
    if (seeded.current) return;
    seeded.current = true;
    setDraft(title ?? "");
    setFailed(null);
  }, [open, title]);

  const close = () => onOpenChange(false);
  const rename = () => {
    // Not while the first one is in flight: a second Enter is a person unsure the first took.
    if (draft.trim() === "" || patch.isPending) return;
    patch.mutate({ chatId, title: draft.trim() });
    close();
  };

  return (
    <>
    {failed !== null && <TitleRefusal error={failed} />}
    <Modal
      open={open}
      onOpenChange={onOpenChange}
      title="Rename conversation"
      footer={
        <>
          <Button
            variant="ghost"
            disabled={auto.isPending}
            onClick={() => auto.mutate(chatId, { onSuccess: close })}
          >
            Name it locally
          </Button>
          <Button
            variant="approve"
            disabled={draft.trim() === "" || patch.isPending}
            onClick={rename}
          >
            Rename
          </Button>
        </>
      }
    >
      <div className="chats-helpers">
        <input
          className="chats-title-input"
          aria-label="Conversation title"
          autoFocus
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          /* Enter commits; Escape is the dialog's own way out. */
          onKeyDown={(event) => {
            if (event.key === "Enter" && !event.nativeEvent.isComposing) {
              event.preventDefault();
              rename();
            }
          }}
        />
        {auto.isError && <AutoTitleRefusal error={auto.error} />}
      </div>
    </Modal>
    </>
  );
}

function TitleRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The name was not changed
      </ErrorNote>
    );
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        not_found:
          "this conversation is gone or archived, so there is nothing left to rename",
      }}
    />
  );
}

function AutoTitleRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return (
      <ErrorNote>The {DAEMON_NAME} is not responding. No name was proposed</ErrorNote>
    );
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        unavailable: "no local model could name this. Nothing has changed",
        conflict:
          "nothing has been said in this conversation yet, so there is nothing to name it after",
      }}
    />
  );
}

/* ----------------------------------------------------------------- model -- */

/* The notes a model row carries before it is picked: where the words go, and whether the model
   can work tools. One place for the wording, shared by the generic rows and the route rows. */
function modelWhyNotes(choice: ModelChoice, localUnavailable: boolean): string[] {
  return [
    choice.brain === "local"
      ? localUnavailable
        ? "not running on this machine"
        : "on this machine"
      : choice.brain === "openrouter"
        ? /* Said before the pick, not after: the local mark answers "is it running here", and
             this one answers whose machine the words end up on. */
          "off this machine: sent to a third-party provider"
        : null,
    /* Only `false` earns a mark. Absent is "nobody asked", the ordinary state of every choice
       nothing has introspected. */
    choice.tools === false ? "cannot use tools" : null,
  ].filter((note): note is string => note !== null);
}

/**
 * Which model answers.
 *
 * The list comes from the daemon (`GET /assistant/models`) and is never written here: neither agent
 * CLI can enumerate its models, so a list in the window would go stale unseen.
 *
 * `""` is the unpinned state (follow the daemon's configuration), named in the menu rather than
 * left as an empty selection.
 */
/**
 * The four answers to "where does this model actually run", in the order the menu offers them.
 *
 * Sections, not a flat list, because the four differ in cost and risk (somebody else's data
 * centre, a third party's, this disk, not yet anywhere). The CLI is first as the common case; models
 * this machine lacks are last, being the only rows that cannot answer today.
 *
 * `installed !== false`, not `=== true`: an older daemon sends no `installed` and every local model
 * it lists was found through `/api/tags`; reading absent as "not downloaded" would move its whole
 * local menu into the section that cannot answer.
 */
const MODEL_SECTIONS: {
  key: string;
  label: string;
  holds: (choice: ModelChoice) => boolean;
}[] = [
  {
    key: "cli",
    label: "On the agent CLI",
    holds: (choice) => choice.brain === "cloud" && routeOf(choice) === null,
  },
  {
    key: "hosted",
    label: "Through OpenRouter",
    // Real OpenRouter rows only: the Gemini API rows also say `openrouter` but have their own route.
    holds: (choice) => choice.brain === "openrouter" && routeOf(choice) === null,
  },
  {
    key: "installed",
    label: "On this machine",
    holds: (choice) => choice.brain === "local" && choice.installed !== false,
  },
  {
    key: "absent",
    label: "Not downloaded yet",
    holds: (choice) => choice.brain === "local" && choice.installed === false,
  },
];

/**
 * The dead time immediately after a missing model is armed for download.
 *
 * Mirrors `ConfirmButton`'s private `DWELL_MS` (same 300 ms on purpose): a double-click would
 * otherwise both arm and confirm the row.
 */
const ARM_DWELL_MS = 300;

/**
 * A byte count as a person reads it. `5230000000` -> `5.2 GB`.
 *
 * Decimal gigabytes, the unit the registry, Ollama and model cards use.
 */
function gigabytes(bytes: number): string {
  return `${(bytes / 1_000_000_000).toFixed(1)} GB`;
}

/**
 * One model this machine does not have: what it weighs, whether it fits, and the way to fetch it.
 *
 * Its own component because the size is a query per model and a hook cannot live in a loop. The
 * interlock stays in the parent: one armed row at a time across the whole menu.
 */
function MissingModelRow({
  choice,
  pull,
  refused,
  armed,
  busy,
  onSelect,
}: {
  choice: ModelChoice;
  pull: LocalPull | null;
  refused: boolean;
  armed: boolean;
  busy: boolean;
  onSelect: () => void;
}) {
  const size = useLocalSize(choice.id);
  const running = pull !== null && pull.state === "running";
  const fit = size.data?.fit ?? "unknown";
  const tooBig = fit === "too_big";
  const bytes = size.data?.bytes ?? null;

  /* What the row says when nothing is happening to it. The size leads, because it is the number
     the decision turns on and the one nothing else in this window can tell somebody.

     `too_big` names BOTH sides. "42.5 GB" alone says nothing about whether that is a lot; "42.5 GB
     — this machine has 15.8 GB" is a sentence somebody can act on, by picking a smaller
     quantisation or by buying memory. A bare refusal is a wall with no door in it.

     A model that fits gets no verdict at all, only its size. Writing "this will work" under every
     row that works is noise a person learns to skip, and skipping it is how they miss the one row
     that says something else. */
  const weight =
    bytes === null
      ? null
      : tooBig && size.data?.memory
        ? `${gigabytes(bytes)}: this machine has ${gigabytes(size.data.memory)}`
        : fit === "tight"
          ? `${gigabytes(bytes)}: fits, with little room left`
          : gigabytes(bytes);

  return (
    <DropdownMenuItem
      key={choice.id}
      /* A model that cannot run is closed rather than armed. Arming it would offer a second click
         that does nothing, which is a worse answer than a row that says why it is not offering. */
      disabled={running || busy || tooBig}
      /* Radix closes the menu on select; both halves of the interlock happen in here, and the
         download is watched from this same menu, so the default is fought exactly as
         `ExtraDirsMenu` below fights it. */
      onSelect={(event) => {
        event.preventDefault();
        onSelect();
      }}
    >
      {choice.label}
      <span className="chats-tool-why">
        {running
          ? /* The percentage when there is one, and Ollama's own word for what it is doing when
               there is not — every download opens on a frame that has not measured itself yet, and
               a bar at 0% would say it is stuck. */
            (pull.percent !== null ? `${pull.percent}%` : pull.status)
          : pull !== null && pull.state === "failed"
            ? /* What Ollama said, not a word of this window's own: the person is being told why a
                 download they asked for did not happen, and Ollama is the only party here that
                 knows. */
              (pull.error ?? "the download failed")
            : refused
              ? "The background service would not start the download"
              : armed
                ? /* Still leads with the weight, because the second click is the one that spends
                     it and this is the last moment it can be reconsidered. */
                  (weight === null
                    ? "click again to download it"
                    : `${weight}: click again to download`)
                : /* `unknown` degrades to exactly what this row said before it could ask: the
                     registry is a third party on the far side of the internet, and a window that
                     turned "could not ask" into a verdict would refuse a working model every time
                     the network hiccuped. */
                  (weight ?? "not downloaded")}
      </span>
    </DropdownMenuItem>
  );
}

/** The companies the model menu opens on, in order, and the mark each is drawn with. */
const COMPANIES: { provider: string; label: string; mark: string }[] = [
  { provider: "anthropic", label: "Claude", mark: "claude" },
  { provider: "openai", label: "GPT", mark: "codex" },
  { provider: "other", label: "Other", mark: "other" },
];

/** The daemon's provider word for a model id: from its group when listed, else from the id. */
function providerOf(id: string, groups: ModelGroup[] | undefined): string {
  const listed = groups?.find((group) => group.models.some((choice) => choice.id === id));
  if (listed) return listed.provider;
  const lower = id.toLowerCase();
  if (lower.startsWith("gpt") || /^o\d/.test(lower)) return "openai";
  if (lower.startsWith("claude") || ["opus", "sonnet", "haiku", "fable"].includes(lower))
    return "anthropic";
  return "other";
}

/** The mark drawn beside a model's name, or none for a provider without one. */
function markOf(provider: string): string | null {
  return provider === "other"
    ? null
    : (COMPANIES.find((company) => company.provider === provider)?.mark ?? null);
}

function ModelMenu({
  model,
  onPick,
  disabled = false,
  children,
  chatId,
  open,
  onOpenChange,
  newChat = false,
}: {
  model: string | null;
  onPick: (model: string | null) => void;
  disabled?: boolean;
  children?: React.ReactNode;
  chatId?: string;
  /** Controlled open state, for a slash command that opens the menu; omitted, the menu is its own. */
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  /** The front door: asks the chat-scoped menu, which carries the agy and Gemini API rows. */
  newChat?: boolean;
}) {
  const catalogue = useAssistantModels(chatId, newChat ? "chat" : undefined);
  // The agent-CLI section is drawn from the daemon's discovered, grouped list when it has one.
  const grouped = useModelGroups(chatId).data;
  const groups = grouped?.groups;
  const localModel = useLocalModel();
  const localUnavailable = localModel.data?.available === false;
  const pull = useLocalPull();
  const startPull = usePullLocalModel();
  /* Which missing model is one click from being fetched. The `ConfirmButton` interlock, kept
     rather than borrowed: that component renders a `Button`, and a button inside a menu is not
     reachable by the menu's own arrow-key navigation, so importing it here would have cost the
     keyboard the row entirely. What is kept is the part that matters — arm, then confirm, in
     place, no dialog.

     Neither of that component's two timers is kept, and for reasons rather than by omission. Its
     4-second disarm defends a control that stays on screen after you look away; a menu closes the
     moment you look away, and closing resets this. Its 300 ms dwell IS kept, as `armedAt` below,
     because a double-click is one gesture and without it a double-click would arm and confirm in
     one motion — which is the whole interlock, defeated by a reflex. */
  const [armed, setArmed] = useState<string | null>(null);
  const armedAt = useRef(0);

  const choices = catalogue.data?.choices ?? [];
  const groupModels = groups?.flatMap((group) => group.models) ?? [];
  const chosen =
    choices.find((choice) => choice.id === model) ??
    groupModels.find((choice) => choice.id === model);
  // Route rows come from the flat list and from the groups alike (agy sits in the groups, the
  // Gemini API only in the flat list), once each.
  const { routes } = splitByRoute([...choices, ...groupModels]);
  // Unpinned shows the configured model's name, not a blank. A pin the daemon never labelled (a
  // name since removed from the config) is shown as a product name rather than as the raw id: it
  // is still what the next turn will actually run.
  // "Model" and not "model": the last fallback is this app's own word for the setting —
  // the ones before it are proper names — and a setting named in lower case beside a
  // caret read as terminal output rather than as a control.
  const configured = catalogue.data?.configured;
  const shown =
    chosen?.label ??
    (model ? displayName(model) : null) ??
    catalogue.data?.configured_label ??
    (configured ? displayName(configured) : null) ??
    "Model";
  const pick = (picked: string) => onPick(picked === "" ? null : picked);
  const configuredProvider = configured ? providerOf(configured, groups) : null;
  // A pick that left the company groups (agy, the Gemini API) keeps its route's mark.
  const shownProvider =
    (chosen ? routeOf(chosen)?.mark : undefined) ??
    markOf(providerOf(model ?? configured ?? "", groups));
  const companies = COMPANIES.map((company) => ({
    ...company,
    groups: (groups ?? [])
      .filter((group) => group.provider === company.provider)
      // The daemon files an agy row by the hosted model's family; the route sections own it.
      .map((group) => ({ ...group, models: group.models.filter((c) => routeOf(c) === null) }))
      .filter((group) => group.models.length > 0),
  })).filter(
    (company) => company.groups.length > 0 || company.provider === configuredProvider,
  );

  return (
    <DropdownMenu
      open={open}
      /* Closing is what disarms. A menu you walked away from is one you closed, which is why this
         needs none of `ConfirmButton`'s timer — see the comment on `armed` above. */
      onOpenChange={(next) => {
        if (!next) setArmed(null);
        onOpenChange?.(next);
      }}
    >
      <DropdownMenuTrigger
        className="chats-tool"
        /* Spelled out: the visible text is a model's NAME, and a control whose whole accessible
           name is "Sonnet 5" announces a fact rather than something you can press. */
        aria-label={`Answered by ${shown}. Change the model`}
        disabled={disabled}
      >
        {shownProvider !== null && <ProviderMark provider={shownProvider} size={14} />}
        {/* Its own span so a long name ellipsizes instead of pushing Send off the row; the
            whole name is on the trigger's accessible name and on this title. */}
        <span className="chats-model-name" title={shown}>
          {shown}
        </span>
        <ChevronDown className="chats-tool-caret" aria-hidden="true" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="chats-meta-menu">
        <DropdownMenuLabel>Which model answers</DropdownMenuLabel>
        {catalogue.isError && (
          <DropdownMenuItem disabled>
            The {DAEMON_NAME} did not say which models it has
          </DropdownMenuItem>
        )}
        {catalogue.data?.config_problem != null && (
          <DropdownMenuItem
            disabled
            title={`${catalogue.data.config_problem.path}: ${catalogue.data.config_problem.error}`}
          >
            nucleos-models.yaml did not load;{" "}
            {catalogue.data.config_problem.using === "last_good"
              ? "the last good copy is in use"
              : "the built-in models are showing"}
          </DropdownMenuItem>
        )}
        {/* One row per company, and its models only on hover. The vendor is the first thing a
            person decides, and a menu that opened on every family of every vendor was a wall of
            names before anybody had chosen whose. Families stay inside a company's one list,
            split by a rule, rather than as headings of their own. */}
        {companies.map((company) => {
          const defaultHere =
            catalogue.data !== undefined && company.provider === configuredProvider;
          return (
            <DropdownMenuSub key={company.provider}>
              <DropdownMenuSubTrigger className="chats-model-company">
                <ProviderMark provider={company.mark} size={14} />
                {company.label}
              </DropdownMenuSubTrigger>
              <DropdownMenuSubContent className="chats-meta-menu chats-model-list">
                <DropdownMenuRadioGroup value={model ?? ""} onValueChange={pick}>
                  {/* The unpinned state, under the company its configured model belongs to. */}
                  {defaultHere && (
                    <DropdownMenuRadioItem value="">
                      Default
                      <span className="chats-tool-why">
                        {catalogue.data?.configured_label ?? catalogue.data?.configured}
                      </span>
                    </DropdownMenuRadioItem>
                  )}
                  {company.groups.map((group, index) => (
                    <DropdownMenuGroup
                      key={`${group.provider}/${group.family}`}
                      aria-label={group.label}
                    >
                      {(index > 0 || defaultHere) && <DropdownMenuSeparator />}
                      {group.models.map((choice) => (
                        <DropdownMenuRadioItem key={choice.id} value={choice.id}>
                          {choice.label}
                        </DropdownMenuRadioItem>
                      ))}
                    </DropdownMenuGroup>
                  ))}
                </DropdownMenuRadioGroup>
              </DropdownMenuSubContent>
            </DropdownMenuSub>
          );
        })}
        {/* One submenu per route that is not a house CLI (agy, the Gemini API), after the
            companies. An empty route is not drawn. */}
        {routes.map(({ route, models }) => (
          <DropdownMenuSub key={route.runner}>
            <DropdownMenuSubTrigger className="chats-model-company">
              <ProviderMark provider={route.mark} size={14} />
              {route.section}
            </DropdownMenuSubTrigger>
            <DropdownMenuSubContent className="chats-meta-menu chats-model-list">
              <DropdownMenuRadioGroup value={model ?? ""} onValueChange={pick}>
                {models.map((choice) => {
                  const notes = modelWhyNotes(choice, localUnavailable);
                  return (
                    <DropdownMenuRadioItem key={choice.id} value={choice.id}>
                      {choice.label}
                      <span className="chats-tool-why">{route.badge}</span>
                      {notes.length > 0 && (
                        <span className="chats-tool-why">{notes.join(" · ")}</span>
                      )}
                    </DropdownMenuRadioItem>
                  );
                })}
              </DropdownMenuRadioGroup>
            </DropdownMenuSubContent>
          </DropdownMenuSub>
        ))}
          {MODEL_SECTIONS.map((section) => {
            // Replaced by the companies above once the daemon has sent its groups.
            if (section.key === "cli" && groups !== undefined) return null;
            const held = choices.filter(section.holds);
            /* An empty section is not drawn at all rather than drawn empty: three of the four are
               empty on an untouched install, and headings over nothing would make the menu look
               like it had lost its contents. */
            if (held.length === 0) return null;
            return (
              <DropdownMenuSub key={section.key}>
                <DropdownMenuSubTrigger className="chats-model-company">
                  {section.label}
                </DropdownMenuSubTrigger>
                <DropdownMenuSubContent className="chats-meta-menu chats-model-list">
                <DropdownMenuRadioGroup value={model ?? ""} onValueChange={pick}>
                {held.map((choice) => {
                  /* A model this machine does not have is not a choice of who answers — it is an
                     action, and it is drawn as one. A `DropdownMenuItem` inside the radio group
                     rather than beside it: the sections above and below it are the same menu and
                     the same list of models, and moving one section out would put the row that
                     says "not downloaded yet" somewhere other than under its own heading. */
                  if (choice.installed === false) {
                    const mine =
                      pull.data && pull.data.model === choice.id ? pull.data : null;
                    /* A refusal from the daemon — a name its catalogue no longer carries, or
                       another download already running — belongs on the row that asked for it and
                       nowhere else. Without this the row would simply go back to saying "not
                       downloaded", which is the silent death this whole menu exists to stop. */
                    const refused =
                      startPull.isError && startPull.variables === choice.id;
                    return (
                      <MissingModelRow
                        key={choice.id}
                        choice={choice}
                        pull={mine}
                        refused={refused}
                        armed={armed === choice.id}
                        busy={startPull.isPending}
                        onSelect={() => {
                          if (armed !== choice.id) {
                            setArmed(choice.id);
                            armedAt.current = Date.now();
                            return;
                          }
                          /* The second half of a double-click lands here within the dwell and is
                             IGNORED — it does not confirm, and it does not disarm either, because
                             disarming would punish the reflex and make the row feel broken. */
                          if (Date.now() - armedAt.current < ARM_DWELL_MS) return;
                          setArmed(null);
                          startPull.mutate(choice.id);
                        }}
                      />
                    );
                  }

                  /* Two facts about a choice, read as one verdict on picking it: where the words
                     go, and whether the model can work the tools a turn reaches for. Composed into
                     one line rather than stacked as two spans, because the row is one line tall. */
                  const why = modelWhyNotes(choice, localUnavailable);

                  return (
                    <DropdownMenuRadioItem
                      key={choice.id}
                      value={choice.id}
                      /* The local route being down is the one reason left that a row here cannot be
                         picked: a model that is not on the disk at all no longer reaches this
                         branch — it is the action above. This one is not answerable from the menu,
                         because what fixes it is starting Ollama and restarting the daemon. */
                      disabled={choice.brain === "local" && localUnavailable}
                    >
                      {choice.label}
                      {why.length > 0 && (
                        <span className="chats-tool-why">
                          {why.join(" · ")}
                        </span>
                      )}
                    </DropdownMenuRadioItem>
                  );
                })}
                </DropdownMenuRadioGroup>
                </DropdownMenuSubContent>
              </DropdownMenuSub>
            );
          })}
        {children}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/**
 * Whether `model` has a KNOWN row that lacks the `effort` level. The row is looked up in the order
 * the dial uses (discovered groups, then the config's catalogue); a model with no row yet is not
 * "lacking" anything, so the caller keeps its effort.
 */
function rowLacksEffort(
  model: string,
  effort: string,
  groups: { models: { id: string; efforts?: string[] }[] }[] | undefined,
  catalogue: { id: string; efforts?: string[] }[] | undefined,
): boolean {
  const row =
    groups?.flatMap((group) => group.models).find((choice) => choice.id === model) ??
    catalogue?.find((choice) => choice.id === model);
  return row !== undefined && !(row.efforts ?? []).includes(effort);
}

/**
 * How hard the model is asked to think, as a slider over the chosen model's own levels.
 *
 * Position 0 is "default" and writes `null`; the rest are the CLI's own words for the levels.
 *
 * The levels are the CHOSEN model's own, so this reads the catalogue: `claude-haiku-4-5` takes no
 * effort at all; Opus 4.6 takes `max` but not `xhigh`, and a shared list would offer levels that
 * error. A model with no levels gets no slider; discovered groups are asked first, then the config.
 */
function EffortSlider({
  model,
  effort,
  onPick,
  disabled = false,
  chatId,
  newChat = false,
}: {
  model: string | null;
  effort: string | null;
  onPick: (effort: string | null) => void;
  disabled?: boolean;
  chatId?: string;
  /** The front door: asks the chat-scoped menu, so an agy or Gemini API pick has its efforts here. */
  newChat?: boolean;
}) {
  const catalogue = useAssistantModels(chatId, newChat ? "chat" : undefined);
  const groups = useModelGroups(chatId).data?.groups;
  const fromGroups = groups
    ?.flatMap((group) => group.models)
    .find((choice) => choice.id === model)?.efforts;
  const chosen = catalogue.data?.choices.find((choice) => choice.id === model);
  // The union stands in only while nothing is pinned — the front door, where the model question is
  // still open.
  // A pinned model the catalogue does not know shows no dial rather than the union's levels.
  const levels =
    fromGroups ??
    chosen?.efforts ??
    (model === null ? (catalogue.data?.efforts ?? []) : []);
  if (levels.length === 0) return null;
  const at = effort === null ? 0 : Math.max(0, levels.indexOf(effort) + 1);

  /* A menu holding the slider, not the slider itself in the row: the row is read all day and the
     effort is changed now and then, so the row carries only its current value. */
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        className="chats-tool"
        aria-label={`Effort ${effort ?? "default"}. Change the effort`}
        disabled={disabled}
      >
        <span className="chats-effort-name">Effort</span>
        {effort ?? "default"}
        <ChevronDown className="chats-tool-caret" aria-hidden="true" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="chats-meta-menu chats-effort-menu">
        <DropdownMenuLabel>How hard it thinks</DropdownMenuLabel>
        {/* The menu's own arrow-key navigation would take the keys the slider moves on. */}
        <div className="chats-effort" onKeyDown={(event) => event.stopPropagation()}>
          <Slider
            steps={["default", ...levels]}
            value={at}
            label="Effort level"
            disabled={disabled}
            onChange={(index) => onPick(index === 0 ? null : levels[index - 1])}
          />
        </div>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/**
 * Both controls, wired to a conversation that already exists.
 *
 * Split from the menus because the front door asks the same questions with no chat: there the
 * answers are state until the first message creates something to write them to.
 */
function ChatModelControls({
  chatId,
  model,
  effort,
  modelOpen,
  onModelOpenChange,
}: {
  chatId: string;
  model: string | null;
  effort: string | null;
  modelOpen?: boolean;
  onModelOpenChange?: (open: boolean) => void;
}) {
  const patch = usePatchChat();
  // The same two reads the dial makes, so the pick is judged against the row the dial would show.
  const catalogue = useAssistantModels(chatId, undefined);
  const groups = useModelGroups(chatId).data?.groups;
  return (
    <>
      <ModelMenu
        model={model}
        disabled={false}
        chatId={chatId}
        open={modelOpen}
        onOpenChange={onModelOpenChange}
        onPick={(picked) =>
          // The daemon keeps a stored effort across a model change, so a pick whose known row lacks
          // that level clears it in the same body; otherwise no `effort` key is sent.
          patch.mutate(
            picked !== null &&
              effort !== null &&
              rowLacksEffort(picked, effort, groups, catalogue.data?.choices)
              ? { chatId, model: picked, effort: null }
              : { chatId, model: picked },
          )
        }
      >
        {patch.isError && <ModelRefusal error={patch.error} />}
      </ModelMenu>
      <EffortSlider
        model={model}
        effort={effort}
        disabled={false}
        chatId={chatId}
        onPick={(picked) => patch.mutate({ chatId, effort: picked })}
      />
    </>
  );
}

/* `BrainPicker` — two buttons named Cloud and Local — stood here, then `BrainMenu`, which offered
   the same two words as a menu. Both asked which ROUTE answered; the pair above asks which MODEL
   and how hard, and the route follows from the answer. */

function ModelRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The model was not changed
      </ErrorNote>
    );
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        conflict:
          "a turn is in flight right now. The model cannot change until it settles",
      }}
    />
  );
}

/* ------------------------------------------------- reach, ceiling, fallback -- */

/** The conversation this control is about, or undefined while the list is still being read. */
function useChatRow(chatId: string): ChatSummary | undefined {
  const chats = useAllChats();
  return (chats.data ?? []).find((row) => row.chat_id === chatId);
}

/**
 * Which folders this conversation may reach beyond the one it runs in.
 *
 * Checkboxes over folders the editor already knows: each is absolute and exists, the two things the
 * daemon refuses a PATCH for. A folder granted and later gone stays checked and listed, or the
 * setting could not be turned off.
 */
function ChatReach({ chatId }: { chatId: string }) {
  const row = useChatRow(chatId);
  const patch = usePatchChat();
  // Not watched: these are wanted as a list of folders, and that does not need re-reading.
  const sessions = useIdeSessions(true);

  const granted = row?.extra_dirs ?? [];
  const known = Array.from(
    new Set([
      ...(sessions.data ?? []).map((session) => session.cwd),
      ...granted,
    ]),
  ).filter((folder) => folder !== row?.cwd);

  const toggle = (folder: string, on: boolean) => {
    const next = on
      ? [...granted, folder]
      : granted.filter((path) => path !== folder);
    patch.mutate({ chatId, extra_dirs: next });
  };

  return (
    <DropdownMenuSub>
      <DropdownMenuSubTrigger disabled={known.length === 0}>
        Also reaches
        <span className="chats-tool-why">
          {known.length === 0
            ? "none yet. Open a folder in your editor"
            : granted.length === 0
              ? "only its own folder"
              : `${granted.length} more`}
        </span>
      </DropdownMenuSubTrigger>
      <DropdownMenuSubContent className="chats-meta-menu">
        <DropdownMenuLabel>Folders its tools may open</DropdownMenuLabel>
        {known.map((folder) => (
          <DropdownMenuCheckboxItem
            key={folder}
            checked={granted.includes(folder)}
            disabled={patch.isPending}
            /* Radix closes the menu on select; several folders are usually granted together, so
               the default is fought here rather than making somebody reopen it each time. */
            onSelect={(event) => event.preventDefault()}
            onCheckedChange={(on) => toggle(folder, on === true)}
          >
            {folder}
          </DropdownMenuCheckboxItem>
        ))}
      </DropdownMenuSubContent>
    </DropdownMenuSub>
  );
}

/** The amounts offered as a ceiling. Presets rather than a number field: this is a guard rail
 *  somebody sets in a second, and a text input invites a typo that reads as a refused turn. */
const CEILINGS = [0.25, 0.5, 1, 2, 5, 10];

/**
 * The most one turn of this conversation may spend.
 *
 * The copy says "per turn" and never "budget": the CLI's flag bounds one invocation and the daemon
 * spawns one per turn, so ten turns at the ceiling cost ten times it.
 */
function ChatCeiling({ chatId }: { chatId: string }) {
  const row = useChatRow(chatId);
  const patch = usePatchChat();
  const ceiling = row?.turn_budget_usd ?? null;

  return (
    <DropdownMenuSub>
      <DropdownMenuSubTrigger>
        Spends at most
        <span className="chats-tool-why">
          {ceiling === null ? "no ceiling" : `$${ceiling.toFixed(2)} a turn`}
        </span>
      </DropdownMenuSubTrigger>
      <DropdownMenuSubContent className="chats-meta-menu">
        <DropdownMenuLabel>Per turn, not per conversation</DropdownMenuLabel>
        <DropdownMenuRadioGroup
          value={ceiling === null ? "" : String(ceiling)}
          onValueChange={(picked) =>
            patch.mutate({
              chatId,
              turn_budget_usd: picked === "" ? null : Number(picked),
            })
          }
        >
          <DropdownMenuRadioItem value="">no ceiling</DropdownMenuRadioItem>
          {CEILINGS.map((amount) => (
            <DropdownMenuRadioItem key={amount} value={String(amount)}>
              ${amount.toFixed(2)} a turn
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuSubContent>
    </DropdownMenuSub>
  );
}

/**
 * Who answers when the chosen model is overloaded or unavailable.
 *
 * One name, though the daemon accepts a list; an ordered list would need drag handles.
 */
function ChatFallback({ chatId }: { chatId: string }) {
  const row = useChatRow(chatId);
  const patch = usePatchChat();
  const catalogue = useAssistantModels();

  const named = (row?.fallback_model ?? "")
    .split(",")
    .filter((name) => name !== "");
  const choices = (catalogue.data?.choices ?? []).filter(
    (choice) => choice.brain === "cloud" && choice.id !== row?.model,
  );
  const shown = catalogue.data?.choices.find(
    (choice) => choice.id === named[0],
  );

  return (
    <DropdownMenuSub>
      <DropdownMenuSubTrigger disabled={choices.length === 0}>
        Falls back to
        <span className="chats-tool-why">
          {shown?.label ?? named[0] ?? "nobody"}
        </span>
      </DropdownMenuSubTrigger>
      <DropdownMenuSubContent className="chats-meta-menu">
        <DropdownMenuLabel>When the model is overloaded</DropdownMenuLabel>
        <DropdownMenuRadioGroup
          value={named[0] ?? ""}
          onValueChange={(picked) =>
            patch.mutate({
              chatId,
              fallback_model: picked === "" ? [] : [picked],
            })
          }
        >
          <DropdownMenuRadioItem value="">
            nobody
            <span className="chats-tool-why">the turn fails instead</span>
          </DropdownMenuRadioItem>
          {choices.map((choice) => (
            <DropdownMenuRadioItem key={choice.id} value={choice.id}>
              {choice.label}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuSubContent>
    </DropdownMenuSub>
  );
}

/* ------------------------------------------- instructions, denials, context -- */

/**
 * Standing instructions for one conversation, appended to the model's own system prompt.
 *
 * Appended, never substituted: the flag that REPLACES the system prompt is deliberately
 * unreachable from here since it would drop the tool descriptions and safety framing.
 *
 * A draft with an explicit Save, like the helpers: this text goes out on every turn, so a patch per
 * keystroke would send half-written instructions.
 */
function ChatInstructions({
  chatId,
  open,
  onOpenChange,
}: {
  chatId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const row = useChatRow(chatId);
  const patch = usePatchChat();
  const [draft, setDraft] = useState("");

  const saved = row?.system_prompt;
  // Seeded once per opening, guarded by the ref for the reason `ChatHelpers` gives: the list behind
  // this is polled, so an effect that merely depended on it would take back what was being typed.
  const seeded = useRef(false);
  useEffect(() => {
    if (!open) {
      seeded.current = false;
      return;
    }
    if (seeded.current || saved === undefined) return;
    seeded.current = true;
    setDraft(saved ?? "");
  }, [open, saved]);

  return (
    <Modal
      open={open}
      onOpenChange={onOpenChange}
      size="md"
      title="Standing instructions"
      description="Added to what this conversation's model is already told, on every turn, not just the first. Nothing here replaces the model's own instructions."
      footer={
        <Button
          variant="approve"
          disabled={patch.isPending}
          onClick={() =>
            patch.mutate(
              // Blank goes as an explicit `null`. `undefined` would be dropped by
              // `JSON.stringify` and read as "leave it alone", which is the one thing emptying
              // the box is not.
              { chatId, system_prompt: draft.trim() === "" ? null : draft },
              { onSuccess: () => onOpenChange(false) },
            )
          }
        >
          Save
        </Button>
      }
    >
      <div className="chats-helpers">
        <label className="chats-helper-field">
          <span>Instructions</span>
          <textarea
            rows={8}
            value={draft}
            onChange={(event) => setDraft(event.target.value)}
            placeholder="Instructions"
          />
        </label>
        {patch.isError && <HelperRefusal error={patch.error} />}
      </div>
    </Modal>
  );
}

/**
 * What this conversation may not reach for.
 *
 * A DENY list, not an allow list: the CLI's allow-listing flag only grants on top of what is
 * already permitted, so it would restrict nothing. Checkboxes over the names the daemon serves; a
 * typed rule matching no tool is only a line on the CLI's stderr, i.e. a restriction never applied.
 */
function ChatDenials({ chatId }: { chatId: string }) {
  const row = useChatRow(chatId);
  const patch = usePatchChat();
  const deniable = useDeniableTools();

  const denied = row?.denied_tools ?? [];
  const tools = deniable.data?.tools ?? [];

  const toggle = (name: string, on: boolean) => {
    const next = on
      ? [...denied, name]
      : denied.filter((tool) => tool !== name);
    patch.mutate({ chatId, denied_tools: next });
  };

  return (
    <DropdownMenuSub>
      <DropdownMenuSubTrigger disabled={tools.length === 0}>
        Cannot use
        <span className="chats-tool-why">
          {denied.length === 0 ? "nothing barred" : `${denied.length} barred`}
        </span>
      </DropdownMenuSubTrigger>
      <DropdownMenuSubContent className="chats-meta-menu chats-denials">
        <DropdownMenuLabel>
          Tools this conversation may not reach for
        </DropdownMenuLabel>
        {tools.map((name) => (
          <DropdownMenuCheckboxItem
            key={name}
            checked={denied.includes(name)}
            disabled={patch.isPending}
            /* Several are usually barred together, so the menu is kept open. */
            onSelect={(event) => event.preventDefault()}
            onCheckedChange={(on) => toggle(name, on === true)}
          >
            {name}
          </DropdownMenuCheckboxItem>
        ))}
      </DropdownMenuSubContent>
    </DropdownMenuSub>
  );
}

/**
 * The two ways to start this conversation over, which are deliberately two.
 *
 * "This is getting expensive" wants a fresh window with a short replay of recent turns (what the
 * daemon does itself past its context threshold); "start again" wants the next turn told nothing.
 *
 * Neither deletes anything: every turn stays in the transcript, which draws a mark where a clear
 * happened.
 */
function ContextControls({ chatId }: { chatId: string }) {
  const fresh = useFreshContext();
  const clear = useClearContext();

  return (
    <div className="chats-context">
      <div className="chats-context-row">
        <Button variant="quiet" disabled={fresh.isPending} onClick={() => fresh.mutate(chatId)}>
          Fresh context
        </Button>
        <Tip name="About fresh context" tip="A new window, told what was recently said." />
      </div>
      {/* The interlock, because this one cannot be undone by pressing it again: the floor only ever
          moves forward. `ConfirmButton` is why this block is menu CONTENT — a menu item would close
          on the first click and collapse two deliberate steps into one. */}
      <div className="chats-context-row">
        <ConfirmButton
          label="Clear context"
          confirmLabel="Keep holding to clear"
          variant="quiet"
          onConfirm={() => clear.mutate(chatId)}
        />
        <Tip name="About clearing context" tip="Hold: the model stops seeing every turn so far; they stay here." />
      </div>
      {fresh.isError && <HelperRefusal error={fresh.error} />}
      {clear.isError && <HelperRefusal error={clear.error} />}
    </div>
  );
}

/**
 * Whether this conversation compacts itself when its context grows past the soft limit.
 *
 * The state is the daemon's row, not a guess made on the click: a write that failed must not be
 * drawn as one that happened, so there is no optimistic flip and a failure says so in the menu.
 * With no row (still loading, or the list failed) the state is unknown, and a clickable off would
 * claim otherwise, so it is disabled; likewise until the list has landed after a write.
 * An engine with no context reading gets a disabled off and a sentence saying why, whatever the row stores.
 */
function AutoCompactSwitch({ chatId }: { chatId: string }) {
  const row = useChatRow(chatId);
  const set = useSetChatAutoCompact();
  const on = row?.auto_compact === true;
  const cannot = row?.cannot_auto_compact === true;

  return (
    <>
      <DropdownMenuCheckboxItem
        checked={on && !cannot}
        disabled={row === undefined || set.isPending || cannot}
        /* Keeps the menu open, so a refusal is read where the switch is. */
        onSelect={(event) => {
          event.preventDefault();
          if (cannot) return;
          set.mutate({ chatId, enabled: !on });
        }}
      >
        Compact automatically
      </DropdownMenuCheckboxItem>
      {cannot && (
        <Tip
          name="About compaction"
          tip="This engine reports no context reading, so this conversation cannot compact itself."
          persist
        />
      )}
      {set.isError && <AutoCompactRefusal error={set.error} />}
    </>
  );
}

function AutoCompactRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. Automatic compaction was not changed
      </ErrorNote>
    );
  }
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        not_found: "This conversation no longer exists. Automatic compaction was not changed",
        forbidden: `The ${DAEMON_NAME} refused the change: this key may not change conversation settings. Automatic compaction was not changed`,
      }}
    />
  );
}

/* --------------------------------------------------------------- helpers -- */

/** A helper as it is being written, before anybody has agreed it is one. */
type HelperDraft = Subagent & {
  model: string | null;
  effort: string | null;
  tools: string[] | null;
};

/** What a fresh row starts as. Named so "add" and "reset" cannot drift apart. No restriction —
 *  the helper inherits the parent's whole surface, exactly as it did before this field existed. */
function blankHelper(): HelperDraft {
  return {
    name: "",
    description: "",
    prompt: "",
    model: null,
    effort: null,
    tools: null,
  };
}

/**
 * Why the daemon would refuse this helper, in the words of what goes wrong — or null.
 *
 * A copy of the daemon door's rules (copies drift), kept because the daemon answers a bad set with
 * a bare 400 and no body. The door stays the authority: this only refuses EARLIER.
 *
 * The rules matter: the CLI parses `--agents` in a try/catch and answers a throw with an empty
 * agent list, so one unbuildable helper silently costs every helper.
 *
 * `knownTools` is threaded in because this is not a component and cannot call `useDeniableTools`.
 */
function whyHelperIsRefused(
  helper: HelperDraft,
  others: HelperDraft[],
  knownTools: string[],
): string | null {
  const name = helper.name.trim();
  if (name === "") return "needs a name: it is what the model calls it by";
  if (name.startsWith("-"))
    return "cannot start with a dash: that reads as a flag";
  if (!/^[A-Za-z0-9_-]+$/.test(name))
    return "letters, digits, dashes and underscores only";
  if (others.some((other) => other !== helper && other.name.trim() === name))
    return "another helper already has this name, and one would replace the other";
  if (helper.description.trim() === "")
    return "needs a description: it is what the model reads to decide whether to use it";
  if (helper.prompt.trim() === "") return "needs instructions to run under";
  // Checked only once the served list has actually arrived — before that every name would read as
  // unknown, and a helper opened with tools already set would flash a refusal it does not deserve.
  // One membership check catches both a typo and a pattern like `Bash(git *)`: neither is ever a
  // name the door serves, so neither is ever a name this list contains.
  if (helper.tools !== null && knownTools.length > 0) {
    const unknown = helper.tools.find((tool) => !knownTools.includes(tool));
    if (unknown !== undefined)
      return `"${unknown}" is not a tool the daemon can grant. A pattern is refused the same as a name it does not know`;
  }
  return null;
}

/**
 * Which tools this helper may call, or "no restriction — inherits" for what it does today.
 *
 * Separate from `ChatDenials`: that takes something away from the whole conversation, this GRANTS
 * a subset to one helper, and null here means "everything", the opposite of empty there. Checkboxes
 * over the served list for `ChatDenials`' reason. The top row is its own checkbox so the default
 * (no restriction) is a visibly selected state.
 */
function HelperToolsControl({
  tools,
  knownTools,
  onChange,
}: {
  tools: string[] | null;
  knownTools: string[];
  onChange: (tools: string[] | null) => void;
}) {
  const toggle = (name: string, on: boolean) => {
    const base = tools ?? [];
    onChange(on ? [...base, name] : base.filter((tool) => tool !== name));
  };

  const label =
    tools === null
      ? "inherits everything"
      : tools.length === 0
        ? "nothing granted"
        : `${tools.length} granted`;

  return (
    <div className="chats-helper-field">
      <span>Tools</span>
      <DropdownMenu>
        <DropdownMenuTrigger
          type="button"
          disabled={knownTools.length === 0}
          className="chats-helper-tools-trigger"
        >
          {label}
        </DropdownMenuTrigger>
        <DropdownMenuContent align="start" className="chats-meta-menu chats-denials">
          <DropdownMenuLabel>Tools this helper may call</DropdownMenuLabel>
          <DropdownMenuCheckboxItem
            checked={tools === null}
            onSelect={(event) => event.preventDefault()}
            onCheckedChange={(on) => onChange(on === true ? null : [])}
          >
            no restriction: inherits the conversation
          </DropdownMenuCheckboxItem>
          <DropdownMenuSeparator />
          {knownTools.map((name) => (
            <DropdownMenuCheckboxItem
              key={name}
              checked={tools !== null && tools.includes(name)}
              disabled={tools === null}
              /* Several are usually granted together, so the menu is kept open. */
              onSelect={(event) => event.preventDefault()}
              onCheckedChange={(on) => toggle(name, on === true)}
            >
              {name}
            </DropdownMenuCheckboxItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>
    </div>
  );
}

/**
 * The helpers this conversation may hand work to.
 *
 * A dialog, not a menu: three text fields, and a menu closes on typeahead. Edited as a draft and
 * saved in one gesture, since a PATCH per keystroke would send half-written whole-set writes.
 *
 * The set is saved WHOLE, as the daemon takes it, so two windows saving at once is last-save-wins.
 */
function ChatHelpers({
  chatId,
  open,
  onOpenChange,
}: {
  chatId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const row = useChatRow(chatId);
  const patch = usePatchChat();
  const catalogue = useAssistantModels();
  const deniable = useDeniableTools();
  const knownTools = deniable.data?.tools ?? [];
  const [draft, setDraft] = useState<HelperDraft[]>([]);

  const saved = row?.agents;
  // Seeded ONCE per opening, which the ref enforces: `saved` is polled and every poll hands back a
  // new array, so an effect depending on it would reseed the draft mid-sentence.
  //
  // `saved === undefined` holds the seeding off until the list arrives; otherwise a dialog opened
  // before the first fetch would seed empty, hide the real helpers and be one Save from deleting them.
  const seeded = useRef(false);
  useEffect(() => {
    if (!open) {
      seeded.current = false;
      return;
    }
    if (seeded.current || saved === undefined) return;
    seeded.current = true;
    setDraft(
      saved.map((agent) => ({
        ...agent,
        model: agent.model ?? null,
        effort: agent.effort ?? null,
        tools: agent.tools ?? null,
      })),
    );
  }, [open, saved]);

  const choices = (catalogue.data?.choices ?? []).filter(
    (choice) => choice.brain === "cloud",
  );
  const refusals = draft.map((helper) =>
    whyHelperIsRefused(helper, draft, knownTools),
  );
  const ready = refusals.every((why) => why === null);
  // Why a helper would be refused is said once as a toast when the reason appears or changes.
  const refusalKey = JSON.stringify(refusals);
  useEffect(() => {
    (JSON.parse(refusalKey) as (string | null)[]).forEach((why, at) => {
      if (why !== null)
        toastManager.add({ type: "info", title: "A helper would be refused", description: why, dedupeKey: `helper-why:${at}:${why}` });
    });
  }, [refusalKey]);

  const change = (at: number, patched: Partial<HelperDraft>) =>
    setDraft((current) =>
      current.map((helper, index) =>
        index === at ? { ...helper, ...patched } : helper,
      ),
    );

  const save = () => {
    patch.mutate(
      // Trimmed here rather than left to the daemon: what is stored is what the next turn is
      // handed, and a helper called "reviewer " is one nothing can call by that name.
      {
        chatId,
        // Spread FIRST, then trim the three that need it. A hand-written field list would type-check
        // a new OPTIONAL field on `Subagent` while never sending it.
        agents: draft.map((helper) => ({
          ...helper,
          name: helper.name.trim(),
          description: helper.description.trim(),
          prompt: helper.prompt.trim(),
        })),
      },
      { onSuccess: () => onOpenChange(false) },
    );
  };

  return (
    <Modal
      open={open}
      onOpenChange={onOpenChange}
      size="md"
      title="Helpers"
      description="Work this conversation can hand off. These are added to any the project already defines. They never hide them."
      footer={
        <>
          <Button
            onClick={() => setDraft((current) => [...current, blankHelper()])}
          >
            Add a helper
          </Button>
          <Button
            variant="approve"
            disabled={!ready || patch.isPending}
            onClick={save}
          >
            Save
          </Button>
        </>
      }
    >
      <div className="chats-helpers">
        {draft.length === 0 && (
          <p className="ui-quiet-compact">
            None yet
            <Tip
              name="What a helper is"
              tip="A helper is a name, what it is for, and the instructions it runs under."
            />
          </p>
        )}

        <ul className="chats-helpers-list">
          {draft.map((helper, index) => (
            // Keyed by position, deliberately. A helper's name is what somebody is editing — keying
            // by it would rebuild the field on every keystroke and take the caret with it.
            <li key={index} className="chats-helper">
              <label className="chats-helper-field">
                <span>Name</span>
                <input
                  value={helper.name}
                  onChange={(event) =>
                    change(index, { name: event.target.value })
                  }
                  placeholder="reviewer"
                />
              </label>
              <label className="chats-helper-field">
                <span>When to use it</span>
                <input
                  value={helper.description}
                  onChange={(event) =>
                    change(index, { description: event.target.value })
                  }
                  placeholder="Describe the helper"
                />
              </label>
              <label className="chats-helper-field">
                <span>Instructions</span>
                <textarea
                  rows={3}
                  value={helper.prompt}
                  onChange={(event) =>
                    change(index, { prompt: event.target.value })
                  }
                  placeholder="Instructions"
                />
              </label>
              <div className="chats-helper-row">
                <label className="chats-helper-field">
                  <span>Model</span>
                  <Select
                    value={helper.model ?? ""}
                    onChange={(event) =>
                      // Changing the model can strip an effort the new one does not take. Cleared
                      // here rather than left to be refused at the door, where the message would be
                      // about a field nobody touched.
                      change(index, {
                        model:
                          event.target.value === "" ? null : event.target.value,
                        effort: null,
                      })
                    }
                  >
                    <option value="">same as this conversation</option>
                    {choices.map((choice) => (
                      <option key={choice.id} value={choice.id}>
                        {choice.label}
                      </option>
                    ))}
                  </Select>
                </label>
                <label className="chats-helper-field">
                  <span>Effort</span>
                  <Select
                    value={helper.effort ?? ""}
                    onChange={(event) =>
                      change(index, {
                        effort:
                          event.target.value === "" ? null : event.target.value,
                      })
                    }
                  >
                    <option value="">its model's default</option>
                    {/* The levels the helper's OWN model takes, or the union while it inherits —
                        the same split the daemon checks against, so the menu cannot offer a level
                        the door would refuse. */}
                    {(helper.model === null
                      ? (catalogue.data?.efforts ?? [])
                      : (choices.find((choice) => choice.id === helper.model)
                          ?.efforts ?? [])
                    ).map((level) => (
                      <option key={level} value={level}>
                        {level}
                      </option>
                    ))}
                  </Select>
                </label>
                <HelperToolsControl
                  tools={helper.tools}
                  knownTools={knownTools}
                  onChange={(tools) => change(index, { tools })}
                />
                <Button
                  variant="danger"
                  onClick={() =>
                    setDraft((current) =>
                      current.filter((_, at) => at !== index),
                    )
                  }
                >
                  Remove
                </Button>
              </div>
            </li>
          ))}
        </ul>

        {patch.isError && <HelperRefusal error={patch.error} />}
      </div>
    </Modal>
  );
}

/** Why the daemon would not take this set. Its own component for the reason `ArchiveRefusal` is:
 *  a refusal has a code and a sentence, and anything else is the daemon not answering at all. */
function HelperRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The helpers were not saved
      </ErrorNote>
    );
  return <RefusalNote refusal={error} />;
}

/* --------------------------------------------------------------- archive -- */

function ArchiveControl({ onArchive }: { onArchive: () => void }) {
  return (
    <div className="chats-archive chats-context-row">
      <Button variant="quiet" onClick={onArchive}>
        Archive
      </Button>
      <Tip name="About archiving" tip="Off the list, with a few seconds to undo; every turn stays readable." />
    </div>
  );
}

function ArchiveRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return (
      <ErrorNote>
        The {DAEMON_NAME} is not responding. The conversation was not archived
      </ErrorNote>
    );
  return <RefusalNote refusal={error} />;
}

/* ------------------------------------------------------- picked up here -- */

/**
 * What was said in the conversation this one was picked up from, drawn above the turns
 * the daemon ran because that is when it happened.
 *
 * Three answers, and they are deliberately three. A transcript this machine no longer
 * has is a 404, and the page then makes NO claim about that half — it draws the turns it
 * does have and says the other half could not be read. An empty list is the different
 * answer, a conversation nobody spoke in, and that one is said out loud. Collapsing the
 * two would tell somebody their conversation was empty because a file moved.
 */
function PickedUp({
  view,
  handed,
  already,
}: {
  view: ReturnType<typeof useIdeConversation>;
  handed: Exchange[];
  /**
   * Whether this conversation has been brought here yet.
   *
   * The lines above are identical either way — that is the point, and it is what makes the
   * moment of picking one up invisible. What differs is the seam UNDER them: before, it is the
   * place the conversation carries on from; after, it is a record of where it did.
   */
  already: boolean;
}) {
  if (view.data === undefined && !view.isError) {
    return (
      <Skeleton label="Reading what was said in the editor" variant="row" count={2} />
    );
  }
  if (view.data === undefined) {
    return (
      <p className="chats-picked-up-unread">
        editor history could not be read
      </p>
    );
  }
  if (view.data.said.length === 0) {
    return (
      <p className="chats-picked-up-cut">
        {already
          ? "picked up from the editor: nobody spoke in it."
          : "nobody spoke in this one."}
      </p>
    );
  }
  return (
    <>
      {/* Said above the text, where the missing part would have been, rather than under it as a
          footnote. A person reads down from the top; the top is exactly where the gap is. */}
      {view.data.cut && (
        <p className="chats-picked-up-cut">
          older messages are not shown
        </p>
      )}
      <ul className="chats-said" aria-label="Said in the editor">
        {view.data.said.map((said, index) => (
          // Keyed by position: these came from a file, in the order they are in it, and
          // nothing here reorders or removes one. A transcript has no id to key by.
          <li
            key={`said-${index}`}
            className={
              said.aside
                ? "chats-said-line chats-said-aside"
                : said.by_owner
                  ? "chats-said-line chats-said-owner"
                  : "chats-said-line"
            }
          >
            {/* No speaker on an aside. It is about the conversation, not a line of it, and a
                "núcleo" label over it would attribute words the model never said. */}
            {!said.aside && (
              <span
                className={
                  said.by_owner
                    ? "chats-said-who chats-said-who-you"
                    : "chats-said-who"
                }
              >
                {said.by_owner ? "you" : SPEAKER_LABEL}
              </span>
            )}
            {/* Text, never markup — this is somebody else's file. `Rich` never emits either:
                it returns data and this page decides what an element is. */}
            {said.aside || said.by_owner ? (
              <p className="chats-said-text">{said.text}</p>
            ) : (
              <div className="chats-said-text">
                <Rich text={said.text} />
              </div>
            )}
          </li>
        ))}
      </ul>
      {/* The seam, and it says the same true thing from either side: everything above happened
          somewhere else and cost nothing here. Only the tense changes. */}
      <p className="chats-picked-up-cut">
        {already
          ? "picked up here: everything above was said in the editor, not billed here."
          : "everything above was said in the editor, at no cost here."}
      </p>
      {/* Only once it HAS continued. Before that there is nothing to disclose about how it did,
          and `WhatItCarries` above has already said what continuing would carry. */}
      {already && (
        <HowItContinued
          handed={handed}
          carries={view.data.context_estimate}
          largestWindow={view.data.largest_window}
        />
      )}
    </>
  );
}

/**
 * Whether the model REMEMBERS what is drawn above this, or was only handed the end of it.
 *
 * A session past the daemon's ceiling is not resumed: the model is given only the last few
 * exchanges, verbatim, before an empty context, so the drawn history must not read as all remembered.
 *
 * `handoff.rs` states the rule this pays: context pressure must leave an auditable record rather
 * than quietly erase how work continued; this disclosure is that audit.
 *
 * Three cases, not two: an empty `handed` on a session that IS over the ceiling means it was picked
 * up before this existed, or the tail could not be taken. Neither "resumed" nor "handed" is true of
 * it, so it is told nothing rather than told wrong.
 */
function HowItContinued({
  handed,
  carries,
  largestWindow,
}: {
  handed: Exchange[];
  carries: number | null;
  largestWindow: number;
}) {
  const [open, setOpen] = useState(false);

  if (handed.length === 0) {
    if (carries === null || carries > largestWindow) return null;
    return (
      <p className="chats-picked-up-cut">
        resumed: the model has all of the above.
      </p>
    );
  }
  return (
    <div className="chats-handed">
      <p className="chats-handed-line">
        this session was larger than any window a model has, so there was
        nothing to resume it into. The model was handed the last{" "}
        {handed.length === 1 ? "exchange" : `${handed.length} exchanges`} of it,
        word for word, in front of an empty context: everything above them is
        here for you to read, not something it remembers.
      </p>
      <button
        type="button"
        className="chats-handed-toggle"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        {open ? "Hide what it was handed" : "Show what it was handed"}
      </button>
      {open && (
        <ul
          className="chats-handed-list"
          aria-label="What the model was handed"
        >
          {handed.map(([asked, answered], index) => (
            // Keyed by position: this is a stored list nothing here reorders or removes from.
            <li key={`handed-${index}`} className="chats-handed-pair">
              <span className="chats-said-who">you</span>
              <p className="chats-said-text">{asked}</p>
              <span className="chats-said-who">{SPEAKER_LABEL}</span>
              <p className="chats-said-text">{answered}</p>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * What is different in this conversation's project, without leaving the app.
 *
 * **A chip beside the folder on the tabs row, not under the transcript**: it is a fact about the
 * project. It opens a panel over the page, not a modal, so the conversation stays where it is.
 *
 * **Files first, lines second**: a count per kind of change and a row per file, whose lines open
 * under it.
 *
 * **It says what it is not.** The daemon takes no snapshot before a turn, so this is what is
 * different NOW, not what the turn did; do not label it otherwise.
 *
 * Closed until asked: opening walks a working tree, so the chip says "Changes" until opened once,
 * then carries the counts it last read.
 */
function ProjectChanges({ chatId }: { chatId: string }) {
  const [open, setOpen] = useState(false);
  const diff = useChatDiff(chatId, open);
  const files = diff.data === undefined ? null : diffFiles(diff.data);
  const added = files?.reduce((sum, file) => sum + file.added, 0) ?? 0;
  const removed = files?.reduce((sum, file) => sum + file.removed, 0) ?? 0;

  const named =
    files === null
      ? "What is different in this project"
      : files.length === 0
        ? "What is different in this project, nothing changed"
        : `What is different in this project, ${plural(files.length, "file")} changed`;

  return (
    <PopoverPrimitive.Root open={open} onOpenChange={setOpen}>
      <PopoverPrimitive.Trigger className="chats-changes-chip" aria-label={named} title={named}>
        <GitCompareArrows className="chats-changes-glyph" strokeWidth={1.5} aria-hidden="true" />
        {files === null && <span>Changes</span>}
        {files !== null && files.length === 0 && <span>No changes</span>}
        {files !== null && files.length > 0 && (
          <>
            <span>{plural(files.length, "file")}</span>
            <LineCounts added={added} removed={removed} />
          </>
        )}
      </PopoverPrimitive.Trigger>
      <PopoverPrimitive.Portal>
        <PopoverPrimitive.Content
          className="chats-changes"
          aria-label="What is different"
          align="end"
          sideOffset={6}
          collisionPadding={12}
        >
          <div className="chats-changes-head">
            <p className="chats-changes-title">What is different in this project</p>
            <Tip
              name="About these changes"
              tip="The working tree against its last commit, as it is now, not only what this conversation did."
            />
          </div>
          {diff.isError && <ChangedRefusal error={diff.error} />}
          {files === null && !diff.isError && (
            <p className="chats-loading">reading the project…</p>
          )}
          {files !== null && files.length === 0 && (
            <p className="chats-changes-clean">nothing in this project has changed</p>
          )}
          {files !== null && files.length > 0 && (
            <ChangedFiles files={files} added={added} removed={removed} />
          )}
        </PopoverPrimitive.Content>
      </PopoverPrimitive.Portal>
    </PopoverPrimitive.Root>
  );
}

const CHANGE_GLYPH: Record<FileChange, typeof FilePen> = {
  modified: FilePen,
  added: FilePlus,
  deleted: FileMinus,
  renamed: FileSymlink,
};

/** The order the kinds are counted in: the common case first. */
const CHANGE_ORDER: FileChange[] = ["modified", "added", "deleted", "renamed"];

/**
 * `+12 −4`: the sign carries the meaning and the tone only reinforces it. A side with nothing on it
 * is left out — `−0` is a number to read that says nothing — and a file with no lines either way
 * (a binary, a bare rename) draws no count at all.
 */
function LineCounts({ added, removed }: { added: number; removed: number }) {
  if (added === 0 && removed === 0) return null;
  return (
    <span className="chats-changes-counts">
      {added > 0 && <span className="chats-changes-added">+{added}</span>}
      {removed > 0 && <span className="chats-changes-removed">−{removed}</span>}
    </span>
  );
}

/**
 * A file's slice of the diff from its first hunk on. The row above it already names the file and
 * what happened to it, so git's header lines would only say it a second time; a slice with no
 * hunk at all (a binary, a bare rename) keeps them, because then they are all there is.
 */
function fromFirstHunk(text: string): string {
  const at = text.search(/^@@ /m);
  return at < 0 ? text : text.slice(at);
}

/**
 * A count per kind of change, then a row per file whose lines open beneath it.
 *
 * A handful of files open together, because then the whole diff is the quickest read; past three
 * they start closed, and the rows are the overview.
 */
function ChangedFiles({
  files,
  added,
  removed,
}: {
  files: DiffFile[];
  added: number;
  removed: number;
}) {
  const [shown, setShown] = useState<ReadonlySet<number>>(
    () => new Set(files.length <= 3 ? files.map((_, at) => at) : []),
  );
  const toggle = (at: number) =>
    setShown((was) => {
      const next = new Set(was);
      if (next.has(at)) next.delete(at);
      else next.add(at);
      return next;
    });

  return (
    <div className="chats-changes-body">
      <div className="chats-changes-summary">
        <ul className="chats-changes-kinds" aria-label="Kinds of change">
          {CHANGE_ORDER.map((change) => {
            const count = files.filter((file) => file.change === change).length;
            if (count === 0) return null;
            const Glyph = CHANGE_GLYPH[change];
            return (
              <li key={change} className="chats-changes-kind">
                <Glyph className="chats-changes-glyph" strokeWidth={1.5} aria-hidden="true" />
                {count} {change}
              </li>
            );
          })}
        </ul>
        <LineCounts added={added} removed={removed} />
      </div>
      <ul className="chats-changes-files" aria-label="Changed files">
        {files.map((file, at) => {
          const Glyph = CHANGE_GLYPH[file.change];
          const cut = file.path.lastIndexOf("/");
          const open = shown.has(at);
          return (
            // Keyed by position: one reading of one diff, drawn whole and never reordered.
            <li key={`file-${at}`} className="chats-changes-file">
              <button
                type="button"
                className="chats-changes-row"
                aria-expanded={open}
                onClick={() => toggle(at)}
              >
                <ChevronRight
                  className="chats-changes-chevron"
                  strokeWidth={1.5}
                  aria-hidden="true"
                />
                <Glyph
                  className="chats-changes-glyph"
                  strokeWidth={1.5}
                  aria-hidden="true"
                />
                <span className="sr-only">{file.change}</span>
                <span className="chats-changes-path" title={file.path}>
                  {cut >= 0 && (
                    <span className="chats-changes-dir">{file.path.slice(0, cut + 1)}</span>
                  )}
                  <span className="chats-changes-name">{file.path.slice(cut + 1)}</span>
                </span>
                <LineCounts added={file.added} removed={file.removed} />
              </button>
              {open && <Diff text={fromFirstHunk(file.text)} label={`Changes to ${file.path}`} />}
            </li>
          );
        })}
      </ul>
    </div>
  );
}

function ChangedRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return (
      <ErrorNote>The {DAEMON_NAME} is not responding. Nothing could be read</ErrorNote>
    );
  }
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        conflict:
          "this conversation has no project, so there is no working tree to compare",
        not_found: "that conversation is no longer here",
      }}
    />
  );
}

/**
 * What this conversation is waiting to be allowed to do.
 *
 * The classifier sends everything not provably read-only for approval, and a chat has no worktree
 * run to park a proposal in, so it asks the person in the window.
 *
 * Urgent on purpose: a turn is held while this stands, and the question stands as long as the CLI
 * lives (it can be answered hours later from another device), so it is drawn where the next thing
 * would have appeared.
 *
 * **On `auto` a question can answer itself, and it is drawn anyway.** A local judge races the
 * person in the same window, so an approved question flickers for a couple of seconds. Holding the
 * render back would hide an automatic approval, which this feature must keep visible.
 */
function Asking({ asks, chatId }: { asks: Ask[]; chatId: string }) {
  const answer = useAnswerAsk(chatId);
  if (asks.length === 0) return null;
  return (
    <ul className="chats-asking" aria-label="Waiting to be allowed">
      {asks.map((ask) => (
        <li key={ask.id} className="chats-asking-line">
          <p className="chats-asking-what" role="status">
            this conversation wants to run <b>{ask.tool}</b>
            {ask.detail !== null && (
              <>
                {": "}
                <code className="chats-asking-detail">{ask.detail}</code>
              </>
            )}
          </p>
          <div className="chats-asking-answer">
            <Button
              type="button"
              intent="go"
              disabled={answer.isPending}
              onClick={() => answer.mutate({ id: ask.id, allow: true })}
            >
              Allow it
            </Button>
            <Button
              type="button"
              disabled={answer.isPending}
              onClick={() => answer.mutate({ id: ask.id, allow: false })}
            >
              Refuse
            </Button>
          </div>
        </li>
      ))}
    </ul>
  );
}

/**
 * What was said to this conversation while it was busy, and has not been sent yet.
 *
 * Outside the transcript, deliberately: a turn is a run with an id and a cost; these have neither
 * (nothing spawned, nothing billed), so a turn-like bubble would claim a run that does not exist.
 * They become turns on their own when the conversation has a slot free.
 *
 * One is taken back by its own id, never by position: the front is sent while on screen, so a
 * position names a different message by the time the button is pressed.
 */
function Waiting({ queued, chatId }: { queued: Waiting[]; chatId: string }) {
  const drop = useDropQueued(chatId);
  if (queued.length === 0) return null;
  return (
    <ul className="chats-waiting" aria-label="Waiting to be sent">
      {queued.map((message) => (
        // Keyed by the daemon's own id, not by position: the front of this list is sent while it
        // is on screen, and a key that moved with it would redraw the wrong row.
        <li key={message.id} className="chats-waiting-line">
          <span className="chats-waiting-who">you · waiting</span>
          {/* Verbatim, and not through `Rich`: it is what a person typed, and a message redrawn
              as bold is a message they did not write. */}
          <p className="chats-waiting-text">{message.text}</p>
          <button
            type="button"
            className="chats-waiting-drop hit-area"
            aria-label={`Do not send: ${message.text}`}
            disabled={drop.isPending}
            onClick={() => drop.mutate(message.id)}
          >
            Don't send this
          </button>
        </li>
      ))}
    </ul>
  );
}

/* ------------------------------------------------------------ transcript -- */

function Transcript({
  turns,
  notices,
  precededBy,
  chatId,
  more,
  find,
  follows,
  keepUp,
  onReuse,
}: {
  turns: Turn[];
  notices: ChatNotice[];
  precededBy: boolean;
  chatId: string;
  /** Whether there are turns older than the first one here. See `Transcript.more`. */
  more: boolean;
  /** A turn to scroll to, from a search. See `found` in `Chats`. */
  find: { turnId: number; at: number } | null;
  /** Whether the box this is drawn in still follows its end. See `useFollowsItsEnd`. */
  follows: { current: boolean };
  /** Takes that box to its end, if it still follows it. Handed to the turns through `KeepsUp`. */
  keepUp: () => void;
  /** Puts a question that was already asked back in the box. See `TurnBlock`. */
  onReuse: (text: string) => void;
}) {
  const older = useOlderTurns(chatId);
  // Which turn is lit, and the stamp of the jump that lit it. The ref, because a jump can be
  // asked for before the conversation it belongs to has finished loading: the effect gives up
  // and the next render tries again, and this is what stops it doing the whole thing twice.
  const [lit, setLit] = useState<number | null>(null);
  const jumped = useRef<number | null>(null);
  // Where this conversation was told to forget everything before, so the mark lands on the right
  // turn. Read here rather than inside each block: it is one fact about the whole transcript.
  const clearedAfter = useChatRow(chatId)?.cleared_after_run_id ?? null;

  /**
   * The turn somebody searched for, brought into view and lit for a moment.
   *
   * By `id` on the element, not a map of refs: one conversation is open, so `turn-7` is unique.
   *
   * A turn not on the page is not an error: a search can land past the hundred turns held, and the
   * conversation then opens at its recent end with "earlier turns" above it.
   */
  useEffect(() => {
    if (find === null || jumped.current === find.at) return;
    const at = document.getElementById(`turn-${find.turnId}`);
    if (at === null) return;
    jumped.current = find.at;
    // Said here rather than left to the scroll event this causes: the end-scroll effect belongs to
    // the PARENT, and parent effects run after a child's, so waiting would let the end-scroll run
    // first and throw the jump away.
    follows.current = false;
    at.scrollIntoView({ block: "center" });
    setLit(find.turnId);
  }, [find, turns.length, follows]);

  // The fade is keyed on the highlight alone: tied to the effect above, a re-render that changed
  // `turns.length` cancelled it and the turn stayed lit forever.
  useEffect(() => {
    if (lit === null) return;
    const dim = setTimeout(() => setLit(null), 2500);
    return () => clearTimeout(dim);
  }, [lit]);

  // Sorting and walking back are done once per change of the transcript and not on every render:
  // a live turn re-renders this list on each chunk, and a long transcript made that quadratic.
  const entries = useMemo(() => interleave(turns, notices), [turns, notices]);
  const previous = useMemo(
    () => entries.map((_, index) => previousTurn(entries, index)),
    [entries],
  );

  // "nothing has been said yet" is about the whole conversation, and a picked-up one holds what was
  // said in the editor. A conversation with only departmental reports is NOT empty, hence `notices`
  // counts here.
  if (turns.length === 0 && notices.length === 0 && precededBy) return null;
  if (turns.length === 0 && notices.length === 0)
    /* The app's one-line absence, said in the app's own component. `.chats-loading` beside it in
       the stylesheet stayed hand-rolled on purpose: a "reading…" line is a wait, not an absence,
       and `Quiet` is the muted rung because there the sentence is the content. */
    return <Quiet says="nothing has been said yet." />;
  return (
    /* Around the turns and not around the whole door, because this is the only subtree that draws
       one: a turn in flight is the one thing here that grows the page on a poll of its own. */
    <KeepsUp.Provider value={keepUp}>
      {/* Above the oldest turn on the page, because that is where the rest of the conversation
          is. It used to simply not be there: a hundred turns came back, the hundred-and-first was
          dropped in silence, and nothing distinguished a conversation that began where you were
          looking from one whose first afternoon had been cut off the top. */}
      {more && (
        <div className="chats-earlier">
          <Button
            variant="ghost"
            disabled={older.isPending}
            onClick={() => older.mutate()}
          >
            {older.isPending ? "Reading…" : "Earlier turns"}
          </Button>
          {older.isError && (
            <ErrorNote>the earlier turns could not be read</ErrorNote>
          )}
        </div>
      )}
      {/* A log, so a reply that lands while the transcript is not focused is announced once, as an
          addition. A wrapper and not the list itself: the list keeps its role (and its tests), and
          `display: contents` keeps the wrapper out of the layout. */}
      <div
        className="chats-log"
        role="log"
        aria-live="polite"
        aria-relevant="additions"
        aria-label="Conversation"
      >
      <ul className="chats-turns" aria-label="Transcript">
        {entries.map((entry, index) =>
          entry.kind === "notice" ? (
            <NoticeBlock
              key={`notice-${entry.notice.id}`}
              notice={entry.notice}
              chatId={chatId}
              latest={entry.notice.from_run_id === turns[turns.length - 1]?.id}
            />
          ) : (
            <TurnBlock
              key={entry.turn.id}
              turn={entry.turn}
              previous={previous[index]}
              clearedAfter={clearedAfter}
              chatId={chatId}
              onReuse={onReuse}
              /* The last one, and only the last one. A CSS animation plays when its element
                 mounts, so marking every turn would fade a forty-turn transcript in as a wall on
                 open; marking the last one means it plays once, on the turn that just arrived,
                 and the ones above it are already there.

                 Compared against the last TURN rather than against the last ENTRY, which is what
                 the interleaving changed: a department that spoke after the final turn would
                 otherwise take the animation off the turn that actually arrived and give it to
                 nothing, since a notice does not draw one. */
              arriving={entry.turn.id === turns[turns.length - 1]?.id}
              lit={lit === entry.turn.id}
            />
          ),
        )}
      </ul>
      </div>
    </KeepsUp.Provider>
  );
}

/** One thing on the transcript: a turn, or a department speaking. */
type Entry = { kind: "turn"; turn: Turn; at: string } | { kind: "notice"; notice: ChatNotice; at: string };

/**
 * PURE: the two lists in one, oldest first.
 *
 * By `created_at`, not id: the two come from different tables with independent sequences. Ties
 * break toward the TURN, so a same-second department report reads as a remark on it. A stable sort,
 * so two same-second notices keep their written order.
 */
function interleave(turns: Turn[], notices: ChatNotice[]): Entry[] {
  const entries: Entry[] = [
    ...turns.map((turn): Entry => ({ kind: "turn", turn, at: turn.createdAt })),
    ...notices.map((notice): Entry => ({ kind: "notice", notice, at: notice.created_at })),
  ];
  return entries.sort((left, right) => {
    if (left.at !== right.at) return left.at < right.at ? -1 : 1;
    if (left.kind === right.kind) return 0;
    return left.kind === "turn" ? -1 : 1;
  });
}

/**
 * PURE: the turn a turn follows, skipping whatever a department said in between.
 *
 * `TurnBlock` uses its predecessor to pick the marks above it (a change of brain, a restart, a
 * rotated context), which are facts about consecutive TURNS; a notice must not be passed in.
 */
function previousTurn(all: Entry[], index: number): Turn | null {
  for (let at = index - 1; at >= 0; at -= 1) {
    const entry = all[at];
    if (entry.kind === "turn") return entry.turn;
  }
  return null;
}

/**
 * What a department said here, drawn as a message and never as a turn.
 *
 * **Attributed, always: that is what protects the reader.** The words come from an agent that may
 * have been reading the web, unfiltered (the writing tool is graded `WritesOwn` because a
 * department already speaks to its owner unfiltered through its delivery). So the source is on the
 * line, not in a tooltip.
 *
 * No answer, cost or status, and no turn chrome: same reason `queued` is not drawn as a turn.
 */
function DepartmentSaid({ notice }: { notice: ChatNotice }) {
  return (
    <li className="chats-notice">
      {/* The who-line stays in the body rather than in `title`: it carries a link, and a title is a string. */}
      <Callout>
        <p className="chats-notice-who">
          <Link className="chats-notice-from" to={`/teams/runs/${notice.team_run_id}`}>
            {notice.from_agent_id}
          </Link>{" "}
          said this while working
        </p>
        <p className="chats-notice-body">{notice.body}</p>
      </Callout>
    </li>
  );
}

const CONTINUE_MESSAGE = "continue";

/**
 * Who is speaking on a notice: NucleOS itself for a restart, an untrusted mark or a compaction's
 * outcome, else a department.
 */
function NoticeBlock({
  notice,
  chatId,
  latest,
}: {
  notice: ChatNotice;
  chatId: string;
  latest: boolean;
}) {
  if (notice.kind === "restart") return <RestartNotice notice={notice} chatId={chatId} latest={latest} />;
  if (notice.kind === "untrusted") return <NucleosSaid notice={notice} />;
  if (notice.kind === "compaction") return <NucleosSaid notice={notice} />;
  return <DepartmentSaid notice={notice} />;
}

/** NucleOS speaking: no source link, because nothing outside NucleOS said this. */
function NucleosSaid({ notice }: { notice: ChatNotice }) {
  return (
    <li className="chats-notice">
      <Callout title="NucleOS">
        <p className="chats-notice-body">{notice.body}</p>
      </Callout>
    </li>
  );
}

/** A restart cut a turn. Continue is offered only under the latest turn: older ones are history. */
function RestartNotice({
  notice,
  chatId,
  latest,
}: {
  notice: ChatNotice;
  chatId: string;
  latest: boolean;
}) {
  const send = useSendMessage(chatId);
  return (
    <li className="chats-notice">
      <Callout title="NucleOS">
        <p className="chats-notice-body">{notice.body}</p>
        {latest && (
          <Button
            variant="ghost"
            disabled={send.isPending}
            onClick={() => send.mutate({ text: CONTINUE_MESSAGE, images: [], idempotencyKey: newIdempotencyKey() })}
          >
            Continue
          </Button>
        )}
        {send.isError && <ErrorNote>the message could not be sent</ErrorNote>}
      </Callout>
    </li>
  );
}

/**
 * Memoised: the transcript polls every 1.5–3 s and holds up to a hundred turns a page, each one
 * parsing its answer's markdown when it renders. A settled turn is the same object from one poll to
 * the next (the incremental read leaves it alone, and structural sharing keeps it on a full one), so
 * only the turns that changed draw again.
 */
const TurnBlock = memo(function TurnBlock({
  turn,
  previous,
  clearedAfter,
  chatId,
  onReuse,
  arriving,
  lit,
}: {
  turn: Turn;
  previous: Turn | null;
  clearedAfter: number | null;
  chatId: string;
  /** Puts this question back in the box, unsent. */
  onReuse: (text: string) => void;
  /** Whether this is the turn at the end of the thread. See `Transcript`. */
  arriving: boolean;
  /** Whether a search just brought somebody here. See `Transcript`. */
  lit: boolean;
}) {
  const marks = marksBetween(previous, turn, clearedAfter);
  const live = turnIsLive(turn.status);
  const classes = ["chats-turn"];
  if (arriving) classes.push("chats-turn-arriving");
  if (lit) classes.push("chats-turn-lit");

  return (
    /* The id is how a search addresses this turn — see the jump in `Transcript`. One conversation
       is open at a time, so a turn's own number is unique on the page. */
    <li id={`turn-${turn.id}`} className={classes.join(" ")}>
      {marks.map((mark, index) => (
        <MarkNote key={index} mark={mark} />
      ))}
      {/* A `/compact` the person asked for: its answer is the handoff the next turns start from,
          so the turn says what it was rather than reading as an ordinary exchange. */}
      {turn.compaction && <p className="chats-turn-label chats-turn-label-compaction">compaction</p>}
      {/* A spontaneous turn (a background task ended) has no owner message: its prompt is the
          daemon's own note, so no user bubble and no "you" label is drawn, only a small marker. */}
      {turn.unprompted ? (
        <p className="chats-mark chats-mark-restart" role="status">
          {taskMarkerText(turn.asked)}
        </p>
      ) : (
        <WhoAsked relayedFrom={turn.relayedFrom} chatId={chatId} turnId={turn.id} />
      )}
      {/* Verbatim, and not through `Rich`: their half is not markdown and is not read as any.
          Somebody who types two asterisks meant two asterisks, and a message redrawn as bold is a
          message they did not send. */}
      {!turn.unprompted && (
      <AskedBubble text={turn.asked}>
        {/* Editing, in the only sense this app can honestly offer.
            A turn is a billed run that already happened, and its answer is in the record; there is
            nothing to rewrite and no history to fork. What a person actually wants after a question
            that came back wrong is to ask a better version of it, and what stops them is retyping
            four lines. So this puts the words back in the box and stops — nothing is sent, nothing
            is deleted, and the turn above stays exactly as it was. */}
        <button
          type="button"
          className="chats-turn-again"
          aria-label="Put this question back in the box to change it"
          title="put it back in the box: nothing is sent until you send it"
          onClick={() => onReuse(turn.asked)}
        >
          <SquarePen className="chats-turn-again-icon" aria-hidden="true" />
        </button>
        {/* With the question, because they were sent with it. They used to be drawn UNDER the
            `núcleo` label — a person's own screenshots, filed in the model's half of the
            exchange — which nobody noticed while both halves were left-aligned and looked the
            same. Moving the question to the right made it obvious. */}
        <TurnPictures paths={turn.images} />
      </AskedBubble>
      )}
      {/* What was said INTO the turn while it worked ("Send now"): the person's own words, drawn
          the way the question is, under the turn they were folded into. */}
      {(turn.saidNow ?? []).map((said, i) => (
        <AskedBubble
          key={`${said.created_at}-${i}`}
          text={said.text}
          note="said while it was working"
        />
      ))}
      <p className="chats-turn-who">{SPEAKER_LABEL}</p>
      {live && <LiveAnswer turnId={turn.id} chatId={chatId} since={turn.createdAt} />}
      {!live && <Thought thought={turn.thought} tokens={turn.thoughtTokens} />}
      {!live && <Plan todos={planOf(turn.did)} />}
      {!live && <WhatItDid did={turn.did} turnId={turn.id} chatId={chatId} settled />}
      {!live && turn.answer !== null && <AnswerBlock text={turn.answer} />}
      {!live && turn.answer === null && (
        <p className="chats-turn-answer chats-turn-answer-empty">
          {/* `answer` already falls back to the row's error, so null here on a failed turn means
              nothing at all was recorded about why. */}
          {turn.status === "failed"
            ? "Turn failed with no reason recorded"
            : "no answer recorded"}
        </p>
      )}
      {!live && <RelaySentNote sent={turn.relayedTo} />}
      {!live && <ForwardTurn chatId={chatId} turn={turn} />}
      <div className="chats-turn-foot">
        {/* Only once the turn has stopped moving. A copy control under an answer that is still
            being written would hand over half a sentence and call it the answer. */}
        {!live && turn.answer !== null && (
          <CopyButton value={turn.answer} label="this answer" />
        )}
        {/* Money only. The daemon's turn rows carry no token breakdown — see `CostLineProps`. */}
        <CostLine costUsd={turn.cost_usd} />
        <ContextFill fill={turn.contextFill} window={turn.window} />
        {/* When it was asked, relative, with the exact time on hover — the same reading the
            runs list gives, because it is the same question being asked of it. */}
        <RelativeTime at={turn.createdAt} />
        <span className="chats-turn-id">#{turn.id}</span>
      </div>
    </li>
  );
});

/**
 * How full the context was, and a word before it is summarised.
 *
 * Warns that the conversation is near the end of what it can hold, and is about to be SUMMARISED in
 * place by the CLI (mild, so the wording must not sound like a threat).
 *
 * The window is the conversation's, never this file's: it arrives on every turn and varies (a
 * picked-up editor conversation gets a wider one), so a turn without it draws the count alone.
 */
function ContextFill({
  fill,
  window,
}: {
  fill: number | null;
  window: number | null;
}) {
  if (fill === null) return null;
  const k = (n: number) => `${(n / 1000).toFixed(1)}k`;
  if (window === null)
    return <span className="chats-turn-fill">{k(fill)} of context</span>;
  // Near, not past. Past is too late to be a warning: this is drawn under the last turn before the
  // summarising, while the next message is still being typed.
  const near = fill >= window * 0.85;
  return (
    <span
      className={
        near ? "chats-turn-fill chats-turn-fill-near" : "chats-turn-fill"
      }
    >
      {`${k(fill)} of ${k(window)}`}
      {/* Short, because of where it is: this hangs off the end of a reading, in the footing
          under every turn, and the full sentence it used to be ran the line to twice the
          width of the two numbers it was qualifying. What a person needs from it is the
          fact, not the explanation — and the explanation is one hover away. */}
      {near && ", earlier turns summarised soon"}
    </span>
  );
}

/**
 * The way out of a turn that is going nowhere.
 *
 * Offered only while the turn is live: cancelling a landed run would mean un-billing it.
 *
 * Stop interrupts the turn and keeps the conversation's process and session, so the next message
 * continues warm. The turn stays in the history, cancelled, with its cost so far: "stop", not "undo".
 */
function useStopControl(
  chatId: string,
  turnId: number | null | undefined,
): { onStop: () => void; pending: boolean; error: unknown } | undefined {
  const stop = useStopTurn(chatId);
  if (turnId == null) return undefined;
  return {
    onStop: () => stop.mutate(turnId),
    pending: stop.isPending,
    // Kept on the control so a refused Stop can say why beside the box: a button that does nothing
    // and says nothing reads as broken.
    error: stop.isError ? stop.error : null,
  };
}

/** Why the daemon would not stop the turn, in its own sentence when it gave one. */
function StopRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return <ErrorNote>The {DAEMON_NAME} is not responding. The turn was not stopped</ErrorNote>;
  return <RefusalNote refusal={error} />;
}

/**
 * A turn as it happens: the words so far, and what it is doing between them.
 *
 * Its own component so the stream lives and dies with the live turn: mounted only where `TurnBlock`
 * decides the turn is in flight, so a settled conversation asks the daemon nothing. The poll is
 * only the fallback for a stream that cannot open or drops.
 *
 * Three states: nothing written and no tool is "thinking…"; a running tool is named; words already
 * written are shown as they arrive.
 */
function LiveAnswer({
  turnId,
  chatId,
  since,
}: {
  turnId: number;
  chatId: string;
  since: string;
}) {
  const live = useLiveTurn(turnId, true, { stream: true, chatId });
  const text = live.data?.text ?? "";
  const doing = live.data?.doing ?? null;
  const keepUp = useContext(KeepsUp);

  // The words drawn are the stream's latest at most once per animation frame: each chunk re-parses
  // the whole answer so far. The status line below reads `text` itself, which is cheap.
  const [shown, setShown] = useState(text);
  const latest = useRef(text);
  latest.current = text;
  const frame = useRef<number | null>(null);
  useEffect(() => {
    if (frame.current !== null) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = null;
      setShown(latest.current);
    });
  }, [text]);
  useEffect(
    () => () => {
      if (frame.current !== null) cancelAnimationFrame(frame.current);
    },
    [],
  );

  /*
   * Follows the words down; only here can it: the list above does not re-render while a turn
   * writes (words arrive on this component's poll), so the parent's scroll effect never fires.
   *
   * `keepUp`, not `scrollIntoView` on the spinner: `Stop`, the footing and changed files are drawn
   * under it, so that left the turn's controls off the bottom. `keepUp` declines when the reader
   * has scrolled away.
   */
  useEffect(() => {
    keepUp();
  }, [keepUp, shown, doing]);

  return (
    <>
      <Thought
        thought={live.data?.thought ?? []}
        tokens={live.data?.thought_tokens ?? null}
      />
      {shown !== "" && (
        <div className="chats-turn-answer chats-turn-writing">
          <Rich text={shown} />
        </div>
      )}
      <Plan todos={planOf(live.data?.did ?? [])} />
      {/* `settled={false}`: the answers are already on this stream — the live route reads it whole
          on every poll — and the database column they would be fetched from is not written until
          the turn ends. */}
      <WhatItDid did={live.data?.did ?? []} turnId={turnId} chatId={chatId} settled={false} />
      <p className="chats-turn-live">
        {/* The logo's `quick` loop, because the three words below can stand unchanged for two
            minutes while a build runs and a page that never moves looks stopped. `LogoMark`
            handles `prefers-reduced-motion` itself (the full still logo), and the empty label
            keeps it `aria-hidden`. */}
        <LogoMark mode="quick" size={18} label="" className="chats-turn-spinner" />
        <span>
          {doing !== null
            ? `running ${doing}…`
            : text === ""
              ? "thinking…"
              : "writing…"}
        </span>
        {/* The seconds, which are the part that says it is still alive. Deliberately outside
            anything a screen reader watches: a live region that re-announced a ticking clock
            once a second would make the page unusable for the person it was meant to help. */}
        <Elapsed since={since} />
      </p>
    </>
  );
}

/**
 * How long this turn has been going, ticking.
 *
 * Its own component so the one-second tick re-renders only this span, not the words, plan and tool
 * list in `LiveAnswer`. The tick is `useNow`'s shared clock, which stops with its last subscriber.
 */
function Elapsed({ since }: { since: string }) {
  const started = Date.parse(since);
  const now = useNow(1000);

  // A timestamp this side cannot read is not drawn as `NaN:aN`. The line above it already says
  // the turn is running, which is the part that matters.
  if (Number.isNaN(started)) return null;
  return (
    <span className="chats-turn-elapsed">{elapsedText(started, now)}</span>
  );
}

/**
 * The pictures a turn was sent with, drawn under what was typed.
 *
 * Fetched one at a time, by path, from the files route: the bytes live under the daemon's root, not
 * on the transcript, so only pictures on screen are read.
 */
function TurnPictures({ paths }: { paths: string[] }) {
  if (paths.length === 0) return null;
  return (
    <ul className="chats-pictures" aria-label="Pictures sent with this message">
      {paths.map((path) => (
        <li key={path}>
          <TurnPicture path={path} />
        </li>
      ))}
    </ul>
  );
}

/**
 * One picture, fetched as bytes and held as an object URL for as long as it is on screen.
 *
 * Not an `<img src>` at the route: daemon requests carry a token and a browser image fetch sends
 * none. The bytes come through the normal client and become an object URL, revoked on unmount.
 */
function TurnPicture({ path }: { path: string }) {
  const [url, setUrl] = useState<string | null>(null);
  const [gone, setGone] = useState(false);
  const [open, setOpen] = useState(false);

  useEffect(() => {
    let live = true;
    let made: string | null = null;
    void fetchFileBlob(path)
      .then((blob) => {
        if (!live) return;
        made = URL.createObjectURL(blob);
        setUrl(made);
      })
      .catch(() => {
        if (live) setGone(true);
      });
    return () => {
      live = false;
      if (made !== null) URL.revokeObjectURL(made);
    };
  }, [path]);

  // Said, not left blank: a picture that was sent and can no longer be read is a fact about the
  // record, and an empty space where one was is indistinguishable from a turn that had none.
  if (gone)
    return (
      <p className="chats-picture-gone">
        a picture sent here can no longer be read
      </p>
    );
  if (url === null)
    return <p className="chats-picture-gone">reading a picture…</p>;
  return (
    <>
      {/* A button and not a bare image: opening one is an action, and an image that grows when
          clicked without ever saying it could is a thing people find by accident. */}
      <button
        type="button"
        className="chats-picture-open"
        aria-label={`Open picture ${path}`}
        onClick={() => setOpen(true)}
      >
        <img
          className="chats-picture"
          src={url}
          alt={`sent with this message: ${path}`}
        />
      </button>
      {open && (
        <PictureOverlay url={url} path={path} onClose={() => setOpen(false)} />
      )}
    </>
  );
}

/**
 * One picture, filling the window, until it is dismissed.
 *
 * Escape closes it as well as the button. It reuses the thumbnail's object URL rather than
 * fetching the bytes again.
 *
 * Rendered through a portal on `document.body`, and it has to be: `.chats-app` is a query
 * container, which is a containing block for `position: fixed` descendants, so in place the
 * lightbox would stop at the rail. Events still bubble through the React tree.
 */
function PictureOverlay({
  url,
  path,
  onClose,
}: {
  url: string;
  path: string;
  onClose: () => void;
}) {
  useEffect(() => {
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", escape);
    return () => window.removeEventListener("keydown", escape);
  }, [onClose]);

  return createPortal(
    <div
      className="chats-picture-overlay"
      role="dialog"
      aria-modal="true"
      aria-label={`Picture ${path}`}
      onClick={onClose}
    >
      <img className="chats-picture-full" src={url} alt={path} />
      {/* `Modal` cannot host this: it is a titled panel in three fixed sizes, and a picture fills the window. */}
      <IconButton icon={X} label="Close picture" />
    </div>,
    document.body,
  );
}

/**
 * That the model thought, and how much — because what it thought cannot be had.
 *
 * The reasoning text cannot be had: every `thinking` block from the CLI arrives as
 * `{"type":"thinking","thinking":"","signature":"…"}`, in the stream and in Claude Code's own
 * transcript files. Only a running `thinking_tokens` estimate arrives, so this is a statement, not a
 * disclosure. If the words ever arrive, `thought` carries them and they unfold under the same line.
 */
function Thought({
  thought,
  tokens,
}: {
  thought: string[];
  tokens: number | null;
}) {
  const [open, setOpen] = useState(false);
  if (thought.length === 0 && tokens === null) return null;
  const size = tokens === null ? null : tokenCount(tokens);
  return (
    <div className="chats-thought">
      {thought.length === 0 ? (
        <p className="chats-thought-line">thought for ~{size} tokens</p>
      ) : (
        <button
          type="button"
          className="chats-thought-toggle"
          aria-expanded={open}
          onClick={() => setOpen(!open)}
        >
          {open
            ? "hide thinking"
            : size === null
              ? "thinking"
              : `thinking · ~${size} tokens`}
        </button>
      )}
      {open &&
        thought.map((text, index) => (
          <p key={`thought-${index}`} className="chats-thought-text">
            {text}
          </p>
        ))}
    </div>
  );
}

/**
 * The plan a turn worked through, which the page had as the word `TodoWrite`.
 *
 * `TodoWrite` carries no path or command, so it would otherwise show as a bare tool name. Absent
 * rather than empty when there is none, as `WhatItDid` is: a heading over no rows reads as a plan
 * that failed to load.
 */
function Plan({ todos }: { todos: Todo[] }) {
  if (todos.length === 0) return null;
  return (
    <ul className="chats-plan" aria-label="The plan">
      {todos.map((todo, index) => (
        // Keyed by position: a plan is a list in an order somebody chose, and the same line can
        // legitimately appear twice.
        <li
          key={`todo-${index}`}
          className={`chats-plan-item chats-plan-${todo.status}`}
        >
          <span className="chats-plan-mark" aria-hidden="true">
            {todo.status === "completed"
              ? "✓"
              : todo.status === "in_progress"
                ? "→"
                : "·"}
          </span>
          <span className="chats-plan-text">{todo.text}</span>
        </li>
      ))}
    </ul>
  );
}

/**
 * What the turn ran, under what it said.
 *
 * Absent rather than empty when there is nothing: a heading over no rows reads as actions that
 * failed to load.
 */
/**
 * What the turn ran — and, when you open one, what it answered.
 *
 * One open at a time: the gesture is "let me check that one", and two long answers unfolded
 * together make a turn unreadable.
 *
 * The answers are NOT on the transcript (see `ToolCall.result`), so this fetches them for its own
 * turn, once, the first time anything is opened. A live turn carries them already.
 */
function WhatItDid({
  did,
  turnId,
  chatId,
  settled,
}: {
  did: ToolCall[];
  turnId: number;
  /** The chat the turn belongs to: turn ids repeat across machines. */
  chatId: string;
  /** Whether the turn has ended. A live turn's answers are not in the database yet. */
  settled: boolean;
}) {
  const [open, setOpen] = useState<number | null>(null);
  const tools = useTurnTools(turnId, settled && open !== null, chatId);
  // The fetched list when there is one, and what the transcript gave otherwise. Same calls in the
  // same order either way — the daemon reads both from one column.
  const calls = tools.data?.did ?? did;

  // A call with a `parent` ran inside a subagent; the agent map shows it there, and listing it
  // here as well would bury the main agent's own steps. `index` stays the position in `did`.
  const mine = did.flatMap((call, index) => (call.parent ? [] : [{ call, index }]));
  if (mine.length === 0) return null;
  return (
    <ul className="chats-turn-did" aria-label="What it did">
      {mine.map(({ call, index }) => {
        // Keyed by position: this is a record of what happened, in order, and nothing reorders or
        // removes an entry. The same tool on the same file twice is two real calls, not a duplicate.
        const key = `${call.name}-${index}`;
        const shown = open === index;
        return (
          <li key={key}>
            <button
              type="button"
              className="chats-turn-did-open"
              aria-expanded={shown}
              aria-label={`${call.name}${call.detail === null ? "" : ` ${call.detail}`} (what it answered)`}
              onClick={() => setOpen(shown ? null : index)}
            >
              <ChevronRight
                className={
                  shown
                    ? "chats-turn-did-caret chats-turn-did-caret-open"
                    : "chats-turn-did-caret"
                }
                aria-hidden="true"
              />
              <span className="chats-turn-did-name">{call.name}</span>
              {call.detail !== null && (
                <span className="chats-turn-did-detail">{call.detail}</span>
              )}
            </button>
            {shown && (
              <ToolAnswer
                call={calls[index] ?? call}
                loading={settled && tools.data === undefined && !tools.isError}
              />
            )}
          </li>
        );
      })}
    </ul>
  );
}

/**
 * What one tool said back.
 *
 * Absence is drawn as absence, not an empty box: a turn recorded before the daemon kept results and
 * a tool that answered nothing look alike, so the line says only "nothing was recorded".
 */
function ToolAnswer({ call, loading }: { call: ToolCall; loading: boolean }) {
  if (loading) {
    return <p className="chats-tool-answer-note">reading what it answered…</p>;
  }
  const text = call.result ?? null;
  if (text === null || text === "") {
    return (
      <p className="chats-tool-answer-note">nothing was recorded for this one</p>
    );
  }
  const whole = call.result_chars ?? text.length;
  const cut = whole > text.length;
  return (
    <div className="chats-tool-answer">
      <pre
        className={
          call.result_failed === true
            ? "chats-tool-answer-text chats-tool-answer-failed"
            : "chats-tool-answer-text"
        }
      >
        <code>{text}</code>
      </pre>
      <div className="chats-tool-answer-foot">
        {/* What is NOT being shown, said plainly. A truncation presented as the whole answer is
            how somebody concludes a command printed nothing after the first thirty lines. */}
        {cut && (
          <span className="chats-tool-answer-cut">
            the first {text.length.toLocaleString()} of{" "}
            {whole.toLocaleString()} characters
          </span>
        )}
        {call.result_failed === true && (
          <span className="chats-tool-answer-error">it answered with an error</span>
        )}
        <CopyButton value={text} label="this tool's answer" />
      </div>
    </div>
  );
}

/**
 * The marker drawn for a turn the assistant started on its own.
 *
 * Its stored prompt is either a placeholder or the daemon's notification text, e.g.
 * `[background task abc123 completed]: Background command "x" (exit code 0)`. Neither is the
 * owner's, so the notification is parsed into a plain sentence and anything else gets a neutral one.
 */
function taskMarkerText(prompt: string): string {
  const status = (word: string) => (word.toLowerCase() === "completed" ? "finished" : word.toLowerCase());
  const parts: string[] = [];
  // Batched notices arrive joined with a newline; each line is one notice.
  for (const raw of prompt.split("\n")) {
    const line = raw.trim();
    const task = /^\[background task \S+ (completed|finished|failed|killed)\](?::\s*(.*))?$/i.exec(line);
    if (task !== null) {
      let description = (task[2] ?? "").trim();
      let exit: string | null = null;
      const code = /\s*\(exit code (-?\d+)\)\s*$/i.exec(description);
      if (code !== null) {
        exit = code[1];
        description = description.slice(0, code.index).trim();
      }
      const lead = `background task ${status(task[1])}`;
      const detail = [description, exit === null ? "" : `exit ${exit}`].filter((s) => s !== "").join(", ");
      parts.push(detail === "" ? lead : `${lead}: ${detail}`);
      continue;
    }
    const agent = /^\[subagent (.+?) (completed|finished|failed)\]/i.exec(line);
    if (agent !== null) parts.push(`subagent ${agent[1]} ${status(agent[2])}`);
  }
  return parts.length > 0 ? parts.join("; ") : "continued after a background task";
}

/**
 * Who put the words at the top of this turn there.
 *
 * "you" is the ordinary answer; a relayed turn drawn under "you" would name the wrong speaker. The
 * name links to the conversation on the far side. An untitled one is described rather than
 * identified (no raw uuid shown); the link still goes there.
 */
function WhoAsked({
  relayedFrom,
  chatId,
  turnId,
}: {
  relayedFrom: RelayedFrom | null;
  chatId: string;
  turnId: number;
}) {
  if (relayedFrom === null)
    return <p className="chats-turn-who chats-turn-who-you">you</p>;
  return (
    <p className="chats-turn-who chats-turn-who-relayed">
      <Link className="chats-turn-relayed-from" to={`/chats/${relayedFrom.chatId}`}>
        {relayedFrom.title ?? "an unnamed conversation"}
      </Link>{" "}
      handed this over <RelayChain chatId={chatId} turnId={turnId} />
    </p>
  );
}

/**
 * What this turn handed to another conversation.
 *
 * Drawn from what the daemon WROTE, not the model's tool call: they differ whenever a relay is
 * refused. An empty list draws nothing. The words are shown, not just the destination.
 */
function RelaySentNote({ sent }: { sent: RelaySent[] }) {
  if (sent.length === 0) return null;
  return (
    <ul className="chats-relay-sent" aria-label="Handed to other conversations">
      {sent.map((relay, index) => (
        <li key={index} className="chats-relay-sent-item">
          <span className="chats-relay-sent-to">
            {"handed to "}
            <Link className="chats-turn-relayed-from" to={`/chats/${relay.chat_id}`}>
              {relay.title ?? "an unnamed conversation"}
            </Link>
          </span>
          <span className="chats-relay-sent-body">{relay.body}</span>
        </li>
      ))}
    </ul>
  );
}

/**
 * The whole path a relayed turn travelled, opened on demand.
 *
 * Behind a button and fetched only once opened: with three hops allowed "B spoke to me" can hide
 * that A began it, but the transcript is re-read every second and a half.
 *
 * The conversation being read is the last step of its own chain and is drawn like the rest.
 */
function RelayChain({ chatId, turnId }: { chatId: string; turnId: number }) {
  const [open, setOpen] = useState(false);
  const chain = useRelayChain(chatId, turnId, open);

  return (
    <span className="chats-relay-chain">
      <button
        type="button"
        className="chats-relay-chain-toggle"
        aria-expanded={open}
        onClick={() => setOpen((was) => !was)}
      >
        {open ? "Hide the path" : "Where did this start?"}
      </button>
      {open && chain.data !== undefined && (
        <ol className="chats-relay-chain-steps" aria-label="The path this turn travelled">
          {chain.data.chain.map((step) => (
            <li key={step.chat_id}>
              <Link className="chats-turn-relayed-from" to={`/chats/${step.chat_id}`}>
                {step.title ?? "an unnamed conversation"}
              </Link>
            </li>
          ))}
        </ol>
      )}
    </span>
  );
}

/**
 * Hands this turn to another conversation.
 *
 * The gesture the model already had and the person did not: `send_to_chat` is on the model's tool
 * list and there was no button anywhere that did the same thing.
 *
 * The text starts as what the turn answered and stays editable, because forwarding is rarely
 * verbatim — the useful version is usually "look at this, and here is why". What travels is what is
 * in the box when it is sent, never what the box was filled with.
 *
 * A turn with no answer offers nothing to forward. Drawing the button anyway would put an empty
 * message one click away, and an empty relay is a turn started in another conversation about
 * nothing.
 */
function ForwardTurn({ chatId, turn }: { chatId: string; turn: Turn }) {
  const [open, setOpen] = useState(false);
  const [text, setText] = useState("");

  if (turn.answer === null) return null;

  return (
    <div className="chats-forward">
      <button
        type="button"
        className="chats-forward-open"
        aria-expanded={open}
        onClick={() => {
          setText(turn.answer ?? "");
          setOpen((was) => !was);
        }}
      >
        {open ? "Cancel" : "Hand to another conversation"}
      </button>
      {open && (
        <ForwardPanel
          chatId={chatId}
          turn={turn}
          text={text}
          onText={setText}
          onSent={() => setOpen(false)}
        />
      )}
    </div>
  );
}

/**
 * The open half of `ForwardTurn`. Its own component so the conversation list (and its poll) is
 * subscribed to only while a panel is open: every settled turn used to subscribe from the moment it
 * was drawn, hundreds of subscriptions on a long transcript, to fill a menu nobody had opened.
 */
export function ForwardPanel({
  chatId,
  turn,
  text,
  onText,
  onSent,
}: {
  chatId: string;
  turn: Turn;
  text: string;
  onText: (text: string) => void;
  onSent: () => void;
}) {
  const chats = useAllChats();
  const forward = useForwardTurn();
  // Forward needs the source turn in the target's own database, so only chats on the source's machine.
  const sourceMachine = chatMachineOf(chatId);
  const elsewhere = (chats.data ?? []).filter((row) => row.chat_id !== chatId && row.machine === sourceMachine);
  // Chats on any other machine cannot be handed the turn (the daemons do not talk to each other), so
  // they get its text as a plain message under a header saying where it came from. A machine that
  // is not answering is left out: the message would not arrive and there is no queue to keep it in.
  const asMessage = useForwardAsMessage();
  const source = (chats.data ?? []).find((row) => row.chat_id === chatId);
  // Title and machine name are untrusted text: collapse every whitespace run (newlines included) so
  // they cannot fake extra header lines.
  const oneLine = (value: string) => value.replace(/\s+/g, " ").trim();
  const sourceLabel = `${oneLine(source?.title ?? source?.first_message ?? "a conversation")} on ${oneLine(source?.machineName ?? "This device")}`;
  const otherMachines = (chats.data ?? []).filter((row) => row.machine !== sourceMachine && !row.unreachable);

  return (
    <>
      {(
        <div className="chats-forward-panel">
          <label className="chats-forward-label" htmlFor={`forward-${turn.id}`}>
            What to send
          </label>
          <textarea
            id={`forward-${turn.id}`}
            className="chats-forward-text"
            value={text}
            onChange={(event) => onText(event.target.value)}
          />
          {elsewhere.length === 0 && otherMachines.length === 0 && (
            <Quiet compact says="No other conversation" />
          )}
          <ul className="chats-forward-targets" aria-label="Hand it to">
            {elsewhere.map((row) => (
              <li key={row.chat_id}>
                <button
                  type="button"
                  className="chats-forward-target"
                  disabled={forward.isPending || text.trim() === ""}
                  onClick={() => {
                    forward.mutate(
                      { toChatId: row.chat_id, fromTurnId: turn.id, text },
                      {
                        onSuccess: onSent,
                        // The daemon's own word for why (`relay_cycle`, `relay_too_deep`,
                        // `owner_away`): each has a different answer.
                        onError: (error) =>
                          toastManager.add({
                            type: "error",
                            title: "Could not hand it over",
                            description: isApiRefusal(error)
                              ? (MESSAGE_SENTENCES[error.code] ?? error.code)
                              : "The conversation was not handed over.",
                            dedupeKey: `forward:${isApiRefusal(error) ? error.code : "other"}`,
                          }),
                      },
                    );
                  }}
                >
                  {row.title ?? row.first_message ?? "New conversation"}
                </button>
              </li>
            ))}
          </ul>
          {otherMachines.length > 0 && (
            <>
              <p
                className="chats-forward-label"
                title="It is sent as a message, not handed over: the other side sees your words under a note of where they came from."
              >
                On another machine
              </p>
              <ul className="chats-forward-targets" aria-label="Send as a message to">
                {otherMachines.map((row) => (
                  <li key={row.chat_id}>
                    <button
                      type="button"
                      className="chats-forward-target"
                      disabled={asMessage.isPending || text.trim() === ""}
                      onClick={() => {
                        asMessage.mutate(
                          { toChatId: row.chat_id, text: `Forwarded from ${sourceLabel}:\n\n${text}` },
                          {
                            onSuccess: onSent,
                            onError: (error) =>
                              toastManager.add({
                                type: "error",
                                title: "Could not send the message",
                                description: isApiRefusal(error)
                                  ? (MESSAGE_SENTENCES[error.code] ?? error.code)
                                  : "The message was not sent.",
                                dedupeKey: `forward-msg:${isApiRefusal(error) ? error.code : "other"}`,
                              }),
                          },
                        );
                      }}
                    >
                      {`${row.title ?? row.first_message ?? "New conversation"} on ${row.machineName ?? "This device"}`}
                    </button>
                  </li>
                ))}
              </ul>
            </>
          )}
        </div>
      )}
    </>
  );
}

/**
 * The brain, restart and clear marks a transcript draws above one turn.
 *
 * The brain mark's copy is deliberately asymmetric: moving *to* the cloud is about where what you
 * type now goes, and moving *to* the local model is about where the answer comes from — the two
 * directions are not mirror images of the same fact.
 *
 * Moving *to* the hosted model earns a third sentence, not a shared one: it is not the CLI's
 * cloud — that word is spoken for — and unlike the local model it does not run on this machine
 * either, so falling into that branch would tell a specific lie, that an answer sent to somebody
 * else's server "was answered on this machine". What IS true of it, the way "leaves this machine"
 * is true of the cloud model, is that it goes to a third-party provider the owner chose from a
 * list, which is the fact this sentence states instead.
 *
 * A clear restarts the session too, so it could carry both marks. It carries only this one, because
 * the restart note's own words — "was read the last few exchanges back" — are exactly what a clear
 * makes untrue.
 */
function MarkNote({ mark }: { mark: Mark }) {
  if (mark.kind === "cleared") {
    return (
      <p className="chats-mark chats-mark-restart" role="status">
        cleared here: everything above stays readable, and the model past this
        point was told none of it
      </p>
    );
  }
  if (mark.kind === "restart") {
    return (
      <p className="chats-mark chats-mark-restart" role="status">
        the conversation restarted here: the model past this point was read the
        last few exchanges back, and remembers nothing older than those
      </p>
    );
  }
  if (mark.kind === "compacted") {
    return (
      <p className="chats-mark chats-mark-compacted" role="status">
        summarised here: the conversation filled its window, so everything
        above was condensed into a summary the model carries on from. Same
        conversation, shorter memory of its early part.
      </p>
    );
  }
  const text =
    mark.to === "cloud"
      ? "moved to the cloud model: from here, what you type leaves this machine"
      : mark.to === "openrouter"
        ? "moved to the hosted model: from here, what you type goes to a third-party provider you chose"
        : "moved to the local model: from here, this is answered on this machine";
  return (
    <p className="chats-mark chats-mark-brain" role="status">
      {text}
    </p>
  );
}

/* -------------------------------------------------------------- composer -- */

export const MESSAGE_SENTENCES: Record<string, string> = {
  turn_in_progress:
    "this conversation already has a turn in flight. It clears on its own once that turn answers",
  kill_switch:
    "the kill switch is engaged; nothing autonomous starts until it is released, and this cannot be sent either",
  no_local_model:
    "no local model is available on this machine, and this conversation is set to answer locally",
  // The relay's own refusals. Each has a different answer, which is why they are sentences here
  // rather than one "something went wrong": a cycle is a different conversation to pick, a chain
  // too deep is nothing you can fix from this window, and an absent owner clears by itself.
  no_such_destination: "that conversation no longer exists, or was archived",
  relay_to_self: "this is the conversation you are already in",
  relay_cycle:
    "that conversation already handed this one a message. Passing it back would go in circles",
  relay_too_deep: "this has already been handed on as far as it goes",
  relay_chain_over_budget:
    "this chain of handovers has spent its ceiling. Raise it in the budget settings to go on",
  owner_away:
    "nothing is handed over while nobody is at the machine to see it arrive",
  remote_origin:
    "a turn that arrived from a messaging channel cannot be handed to another conversation",
  unknown_origin:
    "this turn does not record where it came from, so it cannot be handed on",
  unknown_sender: "the turn being handed over could not be found",
};

/**
 * How many pictures one message may carry.
 *
 * The daemon's own ceiling, said again here so the window stops before the refusal rather than
 * after it. A number duplicated across two codebases is one that drifts, and this one is worth the
 * risk: the alternative is letting somebody attach nine screenshots and telling them at Send.
 */
const MAX_PICTURES = 5;

/**
 * One thing the list can offer, whichever gesture opened it.
 *
 * A `@` and a `/` are the same move — type a sigil, narrow a list, choose — and the arrows, the
 * Enter and the highlight are identical for both. Only what is being listed differs, so that is the
 * only thing this carries: a strong half, a quiet half, and what picking it does.
 */
interface Choice {
  key: string;
  primary: string;
  secondary: string;
  /** Where the choice came from, drawn as its own tag (commands only). */
  badge?: string;
  chosen: () => void;
}

/**
 * The keys a list under the caret owns while it is showing.
 *
 * Shared by both boxes rather than written twice. The arrows, the Enter and the Tab belong to the
 * list for as long as it is open — which is what every editor does and what the hand expects — and
 * two copies of that rule is how one of them comes to disagree the day somebody adds a key.
 *
 * Returns `true` when the key was the list's, so the caller knows not to send.
 */
function listTookTheKey(
  event: { key: string; preventDefault: () => void },
  choices: Choice[],
  highlight: number,
  setHighlight: (next: (was: number) => number) => void,
): boolean {
  if (choices.length === 0) return false;
  if (event.key === "ArrowDown") {
    event.preventDefault();
    setHighlight((was) => (was + 1) % choices.length);
    return true;
  }
  if (event.key === "ArrowUp") {
    event.preventDefault();
    setHighlight((was) => (was - 1 + choices.length) % choices.length);
    return true;
  }
  if (event.key === "Enter" || event.key === "Tab") {
    event.preventDefault();
    choices[Math.min(highlight, choices.length - 1)].chosen();
    return true;
  }
  return false;
}

function Composer({
  chatId,
  chat,
  reuse,
  onNeedsProject,
  refusedRoot = false,
  onRefusedRoot,
  runningTurn,
  chips,
}: {
  chatId: string;
  /** The row, or undefined while the list is still being read. */
  chat: ChatSummary | undefined;
  /** A question lifted out of the transcript, or null. See `ChatDetail`. */
  reuse?: { text: string; at: number } | null;
  /** Open the project picker: something was said to a conversation that has nowhere to run. */
  onNeedsProject?: () => void;
  /** The daemon said `needs_project` for this conversation; see `refusedRoot` in `ChatDetail`. */
  refusedRoot?: boolean;
  /** Report a `needs_project` answer, so the conversation is treated as unrooted from it on. */
  onRefusedRoot?: () => void;
  /**
   * The turn of this conversation running now, or null. The box then offers "Send now", and turns
   * its send button into Stop while it is empty.
   */
  runningTurn?: number | null;
  /**
   * The cache timer and the agent map, after the effort: what the next message is sent into —
   * whether it re-reads the conversation cheaply, and who is still working.
   */
  chips?: React.ReactNode;
}) {
  const turnRunning = runningTurn != null;
  // What was left in this conversation's box is still there when it is opened again: the draft is
  // read once, when the box is made, and written back whenever it changes.
  const [saved] = useState(() => readDraft(chatId));
  const [text, setText] = useState(saved.text);
  const [caret, setCaret] = useState(saved.text.length);
  // Escape closes the list without closing what is being typed: the sigil and what follows it stay
  // in the box. Held as the query it was dismissed AT, so the next letter — a different question —
  // opens it again rather than leaving somebody stuck with a feature they turned off.
  const [dismissed, setDismissed] = useState<string | null>(null);
  const [highlight, setHighlight] = useState(0);
  const [attached, setAttached] = useState<Attachment[]>(saved.images);
  useEffect(() => {
    saveDraft(chatId, { text, images: attached });
  }, [chatId, text, attached]);
  // A picture that could not be read: said beside the box, and the page left standing.
  const [attachError, setAttachError] = useState<string | null>(null);
  // What slash commands answered with, newest last. In memory only: never persisted, never replayed.
  const [cards, setCards] = useState<{ id: number; card: CommandCard }[]>([]);
  // A command the daemon refused: its sentence and the names it suggests. Cleared by the next edit.
  const [slashError, setSlashError] = useState<CommandRefusal | null>(null);
  // Which of the composer's own menus a slash command asked to open (`/model`, `/permissions`).
  const [openMenu, setOpenMenu] = useState<"model_menu" | "permission_menu" | null>(null);
  // Set when a refused held command is put back in the box together with its refusal: that one
  // change of the text is the window's, not an edit, and must not clear what it is shown with.
  const keepSlashError = useRef(false);
  useEffect(() => {
    if (keepSlashError.current) {
      keepSlashError.current = false;
      return;
    }
    setSlashError(null);
  }, [text]);
  const box = useRef<HTMLTextAreaElement | null>(null);
  const send = useSendMessage(chatId);
  const slash = useChatCommand(chatId);
  const sayNow = useSayNow(chatId);
  const project = useChatProject(chatId);
  const queryClient = useQueryClient();
  // Sendable only once the conversation is KNOWN to have a directory. Unknown is not "none", but
  // it is not "some" either, and what is said while it is being read waits the half-second. A
  // `needs_project` answer (`refusedRoot`) outranks a read that still names a directory.
  const rooted = project.data !== undefined && project.data.cwd !== null && !refusedRoot;
  // Send now steers a running turn of a rooted conversation, and carries text only.
  const steerable = turnRunning && rooted && attached.length === 0;
  const held = useHeldMessage(chatId);
  const stop = useStopControl(chatId, runningTurn);
  // Held here rather than inside the toggle, because the toggle and the line below the box are two
  // views of ONE microphone. Two `useDictation` calls would be two recordings.
  const dictation = useDictationInto(text, setText, setCaret, box);

  /**
   * A question put back in the box, and the caret at the end of it.
   *
   * It REPLACES what is in the box rather than appending to it, which is the honest reading of
   * the gesture: somebody pressed the pencil on a specific question because that is the one
   * they want to send a better version of. Appending would leave two half-questions in the box
   * and the send button armed.
   *
   * Keyed on the stamp and not the text — see `reuse` in `ChatDetail` for why.
   */
  const at = reuse?.at ?? null;
  const asked = reuse?.text ?? "";
  useEffect(() => {
    if (at === null) return;
    setText(asked);
    setCaret(asked.length);
    // Next frame, for the reason `write` gives: React has not re-rendered the new value yet, so
    // there is nothing to put a caret at the end OF until it has.
    requestAnimationFrame(() => {
      box.current?.focus();
      box.current?.setSelectionRange(asked.length, asked.length);
    });
    // `asked` is deliberately not a dependency: the stamp is what says this is a new gesture,
    // and including the text would re-run this on nothing whenever an identical question is
    // reused twice.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [at]);

  // A picture is read here, in the window, and travels as base64 inside the message. Not as a path
  // for the model to go and read: it is part of what was said, and the CLI takes it that way —
  // measured, with a magenta square it correctly named.
  const attach = async (files: FileList | File[] | null) => {
    const pictures = Array.from(files ?? []).filter(isPicture);
    if (pictures.length === 0) return;
    try {
      const read = await Promise.all(pictures.map(attachmentFrom));
      setAttachError(null);
      setAttached((was) => [...was, ...read].slice(0, MAX_PICTURES));
    } catch (error) {
      setAttachError(error instanceof Error ? error.message : "could not read the picture");
    }
  };

  // Never both: a command is only ever the first character of the box, and a mention needs
  // whitespace before it, so a live `/` means everything up to the caret has no space in it and
  // there is no mention to find. Computed separately all the same, because relying on that
  // reasoning silently would be relying on two functions in another module agreeing forever.
  const mention = mentionAt(text, caret);
  const command = commandAt(text, caret);
  const live = (at: { query: string } | null) =>
    at !== null && at.query !== dismissed ? at.query : null;

  const files = useChatFiles(chatId, command === null ? live(mention) : null);
  const commands = useChatCommands(chatId, live(command));
  // The whole list, asked for as soon as the box starts with a slash, so a line pasted
  // or restored in one piece is recognised without the picker ever having been open. `/word` goes
  // to the command route only when `word` is a name or alias in it, so a path or a slash in prose
  // stays plain text. Keyed lower-case: the daemon matches names case-insensitively.
  const everyCommand = useChatCommands(chatId, text.trimStart().startsWith("/") ? "" : null);
  const knownCommands = useMemo(() => {
    const known = new Map<string, Command>();
    for (const entry of everyCommand.data?.commands ?? []) {
      known.set(entry.name.toLowerCase(), entry);
      for (const alias of entry.aliases ?? []) known.set(alias.toLowerCase(), entry);
    }
    return known;
  }, [everyCommand.data]);

  // Writing the choice back means moving the caret, and only the element knows how. Set on the next
  // frame because React has not re-rendered the new value yet at the moment this is called.
  const write = (written: { text: string; caret: number }) => {
    setText(written.text);
    setDismissed(null);
    setHighlight(0);
    requestAnimationFrame(() => {
      box.current?.focus();
      box.current?.setSelectionRange(written.caret, written.caret);
      setCaret(written.caret);
    });
  };

  // "Mention a file…" in the "+" menu is the `@` gesture without the keyboard: put one at the caret,
  // after a space when the letter before it is not whitespace, and the completion opens by itself.
  const mentionHere = () => {
    const at = box.current?.selectionStart ?? text.length;
    const lead = at > 0 && !/\s/.test(text[at - 1]) ? " " : "";
    write({
      text: `${text.slice(0, at)}${lead}@${text.slice(at)}`,
      caret: at + lead.length + 1,
    });
  };

  const choices: Choice[] =
    command !== null && live(command) !== null
      ? (commands.data?.commands ?? []).map((hit: Command) => ({
          key: hit.name,
          primary: `/${hit.name}${hit.hint === null ? "" : ` ${hit.hint}`}`,
          // The source is worth saying: two commands can share a name, and which one runs depends
          // on where it came from, so it is its own tag beside the description.
          secondary: hit.description ?? "",
          badge: sourceLabel(hit.source, hit.kind),
          chosen: () => write(withCommand(text, command, hit.name)),
        }))
      : mention !== null && live(mention) !== null
        ? (files.data?.hits ?? []).map((hit: Mention) => ({
            key: hit.path,
            primary: `${hit.name}${hit.is_dir ? "/" : ""}`,
            secondary: hit.path,
            chosen: () =>
              write(withMention(text, mention, hit.path, hit.is_dir)),
          }))
        : [];

  // A file gesture over a conversation with no directory is the one case with something to say and
  // nothing to list. A command gesture never has it: personal and plugin commands exist wherever
  // the conversation runs.
  const nowhere =
    command === null &&
    mention !== null &&
    live(mention) !== null &&
    files.data?.rooted === false;
  const open = choices.length > 0 || nowhere;

  // One place, two ways in: the button and the key. Duplicating the guards into the key handler is
  // how one of them ends up sending an empty turn six months from now.
  // A picture on its own is a message: "what is this?" is a reasonable thing to send with nothing
  // typed, and refusing it because the box is empty would be the window deciding what counts.
  const sayable =
    (text.trim() !== "" || attached.length > 0) && !send.isPending && !slash.isPending;
  const sayItNow = () => {
    const outgoing = text.trim();
    if (outgoing === "" || sayNow.isPending) return;
    sayNow.mutate(outgoing, { onSuccess: () => setText("") });
  };
  /**
   * Run a command line on the command route. `typed` is a line from the box, which is left alone
   * until the daemon has answered (a refusal keeps the words as typed); otherwise it is a held line
   * going out by itself, and a refusal puts it back in the box beside whatever is there now.
   */
  const runCommand = (line: string, typed: boolean) => {
    setSlashError(null);
    slash.mutate(line, {
      onSuccess: (result) => {
        if (result.kind === "card") {
          const card = result.card;
          setCards((was) => [...was, { id: (was[was.length - 1]?.id ?? 0) + 1, card }]);
        }
        if (result.kind === "open") {
          // The window's own control does the rest; the picker is the page's, the menus are here.
          const control = result.control;
          if (control === "model_menu") {
            setOpenMenu("model_menu");
          } else if (control === "permission_menu") {
            setOpenMenu("permission_menu");
          } else if (control === "project_picker") {
            onNeedsProject?.();
          }
        }
        if (typed) {
          setText("");
          clearDraft(chatId);
        }
      },
      onError: (error) => {
        if (isApiRefusal(error) && error.status === 409 && error.code === "needs_project") {
          // Held like a plain message that has no project; see `held.ts`. The daemon has just said
          // this conversation has no directory, whatever this window last read. The read is asked
          // again rather than overwritten with a guess, and the refusal is committed BEFORE the
          // hold lands: the hold re-renders this box at once, and the effect below would otherwise
          // send the line straight back out while the box still believed in a directory.
          flushSync(() => onRefusedRoot?.());
          void queryClient.invalidateQueries({ queryKey: chatKey(keys.chats.project(chatId), chatId) });
          holdMessage(chatId, { text: line, images: [], command: true }, MAX_PICTURES);
          if (typed) {
            setText("");
            clearDraft(chatId);
          }
          onNeedsProject?.();
          return;
        }
        if (!typed) {
          keepSlashError.current = true;
          setText((was) => (was === "" ? line : `${line}\n\n${was}`));
        }
        if (!isApiRefusal(error)) {
          setSlashError({ detail: `The ${DAEMON_NAME} is not responding. Nothing was sent` });
          return;
        }
        const body = (error.body ?? {}) as CommandRefusal;
        setSlashError({ ...body, detail: body.detail ?? error.detail });
      },
    });
  };
  const say = () => {
    if (!sayable) return;
    const trimmed = text.trim();
    // `/name ...` with a name the daemon listed runs on the command route. `//x` is a literal `/x`
    // and anything else starting with a slash (a path, a slash in prose) is plain text.
    const typedName = /^\/([^\s/]\S*)/.exec(trimmed)?.[1];
    const known =
      typedName === undefined ? undefined : knownCommands.get(typedName.toLowerCase());
    if (known !== undefined && attached.length === 0) {
      // A built-in runs anywhere. Anything else may expand into a turn, and a conversation does
      // not start before it knows where it runs: held, marked as a command, exactly as a message.
      if (known.source !== "builtin" && !rooted) {
        setSlashError(null);
        holdMessage(chatId, { text: trimmed, images: [], command: true }, MAX_PICTURES);
        setText("");
        clearDraft(chatId);
        if (project.data !== undefined) onNeedsProject?.();
        return;
      }
      runCommand(trimmed, true);
      return;
    }
    const outgoing = slashEscape(trimmed);
    if (!rooted) {
      // Not sent: a conversation does not start before it knows where it runs. See `held.ts`.
      holdMessage(chatId, { text: outgoing, images: attached }, MAX_PICTURES);
      setText("");
      setAttached([]);
      if (project.data !== undefined) onNeedsProject?.();
      return;
    }
    // The box lets the words go at once and gives them back, as typed, if the daemon refuses: a
    // person is not made to look at their own message sitting in a box that has already sent it.
    const snapshot = { text, images: attached };
    setText("");
    setAttached([]);
    clearDraft(chatId);
    send.mutate(
      { text: outgoing, images: snapshot.images, idempotencyKey: newIdempotencyKey() },
      {
        onError: () => {
          setText((was) => (was === "" ? snapshot.text : `${snapshot.text}\n\n${was}`));
          setAttached((was) => [...snapshot.images, ...was].slice(0, MAX_PICTURES));
        },
      },
    );
  };

  // A suggested name replaces the one that was typed, and the caret lands just after it. After
  // `/help <name>` (or `/commands <name>`) the name that was not found is the argument, so the
  // suggestion replaces that and the command asked with stays.
  const suggest = (name: string) => {
    const asked = /^(\s*\/(\S+)\s+)(\S+)/.exec(text);
    if (asked !== null && ["help", "commands"].includes(asked[2].toLowerCase())) {
      const head = asked[1];
      write({
        text: `${head}${name}${text.slice(asked[0].length)}`,
        caret: head.length + name.length,
      });
      return;
    }
    const lead = /^\s*/.exec(text)?.[0].length ?? 0;
    write({
      text: text.replace(/^(\s*)\/\S+/, `$1/${name}`),
      caret: lead + 1 + name.length,
    });
  };

  // The held message goes out the moment there is somewhere for it to run. Taken out of the store
  // BEFORE the send, so a re-render mid-flight cannot send it twice; a send that fails puts the
  // words back in the box rather than losing them.
  // A held command line goes back to the command route it was meant for, never out as plain text.
  useEffect(() => {
    if (!rooted || held === null) return;
    const message = takeHeld(chatId);
    if (message === null) return;
    if (message.command === true) {
      runCommand(message.text, false);
      return;
    }
    send.mutate({ ...message, idempotencyKey: newIdempotencyKey() }, {
      onError: () => {
        setText((was) => (was === "" ? message.text : `${message.text}

${was}`));
        setAttached((was) => [...message.images, ...was].slice(0, MAX_PICTURES));
      },
    });
    // `send` is a fresh object every render; the trigger is the project arriving or a hold landing.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rooted, held, chatId]);

  // Back into the box, unsent: the way to change your mind about something held.
  const unhold = () => {
    const message = takeHeld(chatId);
    if (message === null) return;
    setText((was) => (was === "" ? message.text : `${message.text}

${was}`));
    setAttached((was) => [...message.images, ...was].slice(0, MAX_PICTURES));
    requestAnimationFrame(() => box.current?.focus());
  };

  return (
    <form
      className="chats-composer"
      onSubmit={(event) => {
        event.preventDefault();
        say();
      }}
    >
      {held !== null && (
        /* Above the box, drawn as what it is: your message, on your side, in your bubble — dashed,
           because it has not happened yet, and labelled with why. The way on is the question in the
           middle of the window. */
        <div className="chats-held" role="status" aria-label="Held message">
          <p className="chats-held-label">
            <Clock className="chats-held-icon" aria-hidden="true" />
            Not sent · waiting for a project
          </p>
          <p className="chats-turn-asked chats-held-bubble">
            {held.text}
            {held.images.length > 0 &&
              ` (+${plural(held.images.length, "picture")})`}
          </p>
          <button type="button" className="chats-held-edit" onClick={unhold}>
            Edit
          </button>
        </div>
      )}
      {nowhere && (
        <Quiet compact says="No directory" />
      )}
      {cards.map(({ id, card }) => (
        <SlashCard
          key={id}
          card={card}
          chatId={chatId}
          onDismiss={() => setCards((was) => was.filter((entry) => entry.id !== id))}
        />
      ))}
      {slashError !== null && (
        <Quiet
          compact
          announce
          says={slashError.detail ?? "That command was refused"}
          action={
            slashError.suggestions === undefined || slashError.suggestions.length === 0 ? undefined : (
              <>
                {slashError.suggestions.map((name) => (
                  <button
                    key={name}
                    type="button"
                    className="chats-slash-suggestion"
                    onClick={() => suggest(name)}
                  >
                    /{name}
                  </button>
                ))}
              </>
            )
          }
        />
      )}
      {choices.length > 0 && (
        <Choices
          label={command === null ? "Files to mention" : "Commands to run"}
          choices={choices}
          highlight={highlight}
          truncated={command === null && files.data?.truncated === true}
        />
      )}
      {attached.length > 0 && (
        <ul className="chats-attached" aria-label="Attached pictures">
          {attached.map((picture, index) => (
            <li key={`attached-${index}`} className="chats-attached-item">
              <Image
                className="chats-attached-thumb"
                alt={`attached picture ${index + 1}`}
                src={`data:${picture.media_type};base64,${picture.data}`}
                width={64}
                height={64}
              />
              <button
                type="button"
                className="chats-attached-drop hit-area"
                aria-label={`Remove attached picture ${index + 1}`}
                onClick={() =>
                  setAttached((was) => was.filter((_, at) => at !== index))
                }
              >
                <X className="chats-tool-icon" aria-hidden="true" />
              </button>
            </li>
          ))}
        </ul>
      )}
      {/* The visible "Message" label went with the frame; the textarea has carried its own
          `aria-label` all along, so the accessible name is exactly what it was. */}
      <ComposerBox
        text={text}
        boxRef={box}
        stop={stop}
        sendDisabled={!sayable}
        onSubmit={say}
        onText={(value, at) => {
          setText(value);
          setCaret(at);
          setDismissed(null);
          setHighlight(0);
        }}
        // The caret moves without the text changing — arrows, a click, Home. What is being typed
        // is read from where the caret IS, so every one of those has to be heard or the list goes
        // stale against a position it no longer describes.
        onSelect={setCaret}
        // Pasting is the gesture: a screenshot goes to the clipboard and then into the box, and
        // anything that made you save it to a file first would be a step nobody takes.
        onPaste={(event) => {
          const pictures = Array.from(event.clipboardData.files).filter(
            isPicture,
          );
          if (pictures.length === 0) return;
          // Only when there IS a picture: a plain text paste must stay a text paste.
          event.preventDefault();
          void attach(pictures);
        }}
        // While a list is open the arrows and the Enter belong to it: a list under the caret owns
        // them for as long as it is showing, which is what every editor does and what the hand
        // already expects. Then Escape; Enter-without-Shift is the box's own and calls `say`.
        onKeyDown={(event) => {
          if (listTookTheKey(event, choices, highlight, setHighlight))
            return true;
          if (open && event.key === "Escape") {
            event.preventDefault();
            setDismissed(live(command) ?? live(mention));
            return true;
          }
          return false;
        }}
        // Voice sits on the line being typed on, as its sibling, at the top right: away from send
        // at the bottom right. They are the two controls that both mean "begin", and a flex
        // sibling reserves nothing and overlaps nothing when it grows to show the phase label.
        line={<DictateToggle dictation={dictation} />}
        actions={
          <>
            {/* The way in for anything not on the clipboard: pictures, small text files, more
                folders, the web. One "+" rather than a bare file input. */}
            <PlusMenu
              chatId={chatId}
              onPictures={(files) => void attach(files)}
              onText={(context) =>
                setText((was) => (was === "" ? context : `${was}\n${context}`))
              }
              onMention={mentionHere}
            />
            {chat !== undefined && (
              <ChatModelControls
                chatId={chatId}
                model={chat.model}
                effort={chat.effort}
                modelOpen={openMenu === "model_menu"}
                onModelOpenChange={(next) => setOpenMenu(next ? "model_menu" : null)}
              />
            )}
            {chips}
            <span className="chats-composer-gap" />
            {/* The one word about the microphone, on a row that exists at this height whether it
                says anything or not. It shrinks rather than grows, with the whole sentence on
                `title`. */}
            {dictation.trouble !== null && (
              <span
                className="chats-dictation-trouble"
                title={dictation.trouble}
              >
                {dictation.trouble}
              </span>
            )}
            {/* Last before send, because it is the answer most likely to be changed in the moment
                of sending — "actually, plan this one" — and the hand is already on that corner. */}
            <PermissionMenu
              chatId={chatId}
              open={openMenu === "permission_menu"}
              onOpenChange={(next) => setOpenMenu(next ? "permission_menu" : null)}
            />
            {steerable && text.trim() !== "" && (
              <Button
                type="button"
                variant="quiet"
                disabled={sayNow.isPending}
                onClick={sayItNow}
                title="say it to the running turn instead of waiting"
              >
                Send now
              </Button>
            )}
          </>
        }
      />
      {send.isError && <MessageRefusal error={send.error} />}
      {sayNow.isError && <MessageRefusal error={sayNow.error} />}
      {stop?.error != null && <StopRefusal error={stop.error} />}
      {attachError !== null && (
        <Quiet compact announce says={attachError} />
      )}
    </form>
  );
}

/**
 * What the caret is offering, above the box rather than below it.
 *
 * Above because the box sits at the bottom of the window: a list drawn under it would open off the
 * edge of the panel, which is the one place it cannot be read.
 *
 * One component for files and for commands. The two are the same gesture with different contents,
 * and a second copy of this would be a second place for the highlight, the keys and the truncation
 * note to drift apart.
 */
function Choices({
  label,
  choices,
  highlight,
  truncated,
}: {
  label: string;
  choices: Choice[];
  highlight: number;
  truncated: boolean;
}) {
  return (
    <ul className="chats-mentions" aria-label={label}>
      {choices.map((choice, index) => (
        <li key={choice.key}>
          <button
            type="button"
            className={
              index === highlight
                ? "chats-mention chats-mention-on"
                : "chats-mention"
            }
            aria-current={index === highlight}
            // The mouse must not take focus off the box: the caret is the whole state this list
            // reads from, and a blur would move it before the click ever lands.
            onMouseDown={(event) => event.preventDefault()}
            onClick={choice.chosen}
          >
            <span className="chats-mention-name">{choice.primary}</span>
            <span className="chats-mention-path">{choice.secondary}</span>
            {choice.badge !== undefined && (
              <span className="chats-mention-source">{choice.badge}</span>
            )}
          </button>
        </li>
      ))}
      {truncated && (
        <li className="chats-mentions-cut">
          more than these. Keep typing to narrow it
        </li>
      )}
    </ul>
  );
}

function MessageRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error))
    return <ErrorNote>The {DAEMON_NAME} is not responding. Nothing was sent</ErrorNote>;
  return <RefusalNote refusal={error} sentences={MESSAGE_SENTENCES} />;
}
