import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { pluralWord } from "../lib/plural";
import { useIsPhone } from "../lib/useIsPhone";
import { useNavigate, useSearch } from "@tanstack/react-router";
import { X } from "lucide-react";
import { BrainPanel } from "../brain/BrainPanel";
import { CapturePanel } from "../brain/CapturePanel";
import { CapturesWaiting } from "../brain/CapturesWaiting";
import { AboutYou } from "../brain/knowledge/AboutYou";
import { AreasView } from "../brain/knowledge/AreasView";
import { KnowledgePanel } from "../brain/knowledge/KnowledgePanel";
import { ToolRequests } from "../brain/knowledge/ToolRequests";
import { WaitingPanel } from "../brain/knowledge/WaitingPanel";
import { UnifiedList } from "../brain/UnifiedList";
import { rememberView, rememberedView } from "../brain/view-memory";
import { WeeklyReview } from "../brain/WeeklyReview";
import { Themes } from "../brain/Themes";
import { useGraphThemes } from "../data/themes";
import { ForceGraph } from "../brain/ForceGraph";
import { buildModel } from "../brain/graph-model";
import type { GFilters } from "../brain/graph-types";
import { GraphFilters, defaultGraphFilters } from "../brain/GraphFilters";
import { GraphLegend } from "../brain/GraphLegend";
import { formatItem, itemOfNode, nodeIdOf, parseItem, type BrainView, type ItemRef } from "../brain/item-ref";
import { validateBrainSearch, type BrainSearch } from "../brain/search";

export { validateBrainSearch, type BrainSearch };
import { Segments } from "../brain/Segments";
import { FolderTree } from "../brain/folders/FolderTree";
import { useFolderTree } from "../data/brain-folders";
import { useOpenCaptures } from "../data/captures";
import { useKnowledge, type Known } from "../data/knowledge";
import { useLoadoutTools } from "../data/loadout-tools";
import { useNotesGraph, useCreateNote, useOwnerNotes } from "../data/owner-notes";
import { useProjects } from "../data/system";
import { Button, ErrorNote, PageHeader, Quiet, Skeleton, StateView, useDelayedLoading } from "../ui";
import { DAEMON_NAME } from "../copy";
import "./brain.css";

/**
 * Brain — the owner's notes (which no agent ever reads) and what the agent has been taught.
 *
 * A capture box above one attention-ordered list of both; the `List | Graph` switch is where they
 * are drawn as a map. The view and the
 * selected item live in the address (`?view=`, `?item=`), so a reload or a shared link lands on the
 * same thing, and "back" walks from item to item.
 */
export function Brain() {
  const { view, item, area } = useBrainSearch();
  const navigate = useNavigate();
  const rawView = (useSearch({ strict: false }) as Record<string, unknown>).view;
  // On a phone the graph is optional: it leaves the switch and waits behind "Ver grafo".
  const phone = useIsPhone();
  const options = phone && view !== "graph" ? VIEWS.filter(([id]) => id !== "graph") : VIEWS;

  // A bare /brain opens on the last view chosen. Only on arrival: the address then
  // carries it, so back/forward and shared links keep meaning what they say.
  useEffect(() => {
    const remembered = rememberedView();
    if (rawView !== undefined || remembered === null || remembered === "folders") return;
    void navigate({
      to: "/brain",
      search: (prev: Record<string, unknown>) => brainSearch({ ...validateBrainSearch(prev), view: remembered }),
      replace: true,
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps -- arrival only
  }, []);

  // Switching view replaces the entry; picking an item pushes one.
  const showView = (next: BrainView) => {
    rememberView(next);
    void navigate({
      to: "/brain",
      search: (prev: Record<string, unknown>) => brainSearch({ ...validateBrainSearch(prev), view: next }),
      replace: true,
    });
  };
  const showArea = (next: string) =>
    void navigate({
      to: "/brain",
      search: (prev: Record<string, unknown>) => brainSearch({ ...validateBrainSearch(prev), area: next }),
      replace: true,
    });
  const showItem = (next: string) =>
    void navigate({
      to: "/brain",
      search: (prev: Record<string, unknown>) => brainSearch({ ...validateBrainSearch(prev), item: next }),
    });
  const closeItem = () =>
    void navigate({
      to: "/brain",
      search: (prev: Record<string, unknown>) => brainSearch({ ...validateBrainSearch(prev), item: undefined }),
    });

  return (
    <>
      <PageHeader
        title="Brain"
        actions={
          <div className="brain-head">
            <Tally />
            <Themes />
            <Segments label="View" value={view} options={options} onChange={showView} />
            {phone && view !== "graph" && (
              <Button variant="ghost" onClick={() => showView("graph")}>
                Ver grafo
              </Button>
            )}
          </div>
        }
      />

      {view === "graph" ? (
        // The map takes the whole page under the header: the capture box and the weekly review
        // move into the canvas's own tool overlay instead of pushing it down.
        <div className="brain-page brain-page-graph">
          <BrainGraphView item={item} onItem={showItem} onClose={closeItem} />
        </div>
      ) : view === "areas" ? (
        <div className="brain-page">
          <AreasView slug={area} onSlug={showArea} />
        </div>
      ) : view === "folders" ? (
        <div className="brain-page">
          <Capture />
          <FolderTree onItem={showItem} />
          <BrainItemPanel item={item} onItem={showItem} onClose={closeItem} />
        </div>
      ) : (
        <div className="brain-page">
          <Capture />
          <WeeklyReview onItem={showItem} />
          <BrainListView item={item} onItem={showItem} onClose={closeItem} />
        </div>
      )}
    </>
  );
}

/**
 * The page's answer to "is everything fine?", in one line: how many notes, how many lessons the
 * agent has in force, and what is held for the owner — each named by its noun, because the queue's
 * own phrase belongs to the Waiting page alone (`one-waiting-phrase.test.ts`). A figure
 * that has not loaded is a dash, never a zero — a zero would claim an answer the daemon has not given.
 */
function Tally() {
  const notes = useOwnerNotes("all");
  const knowledge = useKnowledge();
  const asked = useOpenCaptures();
  const count = <T,>(rows: T[] | undefined, keep: (row: T) => boolean) =>
    rows === undefined ? "—" : String(rows.filter(keep).length);
  const tools = useLoadoutTools("proposed");
  // A source that failed is unknown, not zero: its figure becomes a dash with a title instead of
  // disappearing, which would read as "nothing pending".
  const proposed =
    (knowledge.data?.filter((row) => row.status === "proposed").length ?? 0) +
    (Array.isArray(tools.data) ? tools.data.length : 0);
  const open = asked.data?.length ?? 0;
  const folders = useFolderTree();
  const unfiled = folders.data?.unfiled ?? 0;
  return (
    <p className="brain-tally">
      <span>
        <b>{count(notes.data, (note) => note.state === "active")}</b> notes
      </span>
      <span>
        <b>{count(knowledge.data, (row) => row.status === "active")}</b> lessons
      </span>
      {asked.isError ? (
        <span className="brain-tally-asks" title="The questions could not be read">
          <b>—</b> questions
        </span>
      ) : (
        open > 0 && (
          <span className="brain-tally-asks">
            <b>{open}</b> {pluralWord(open, "question")}
          </span>
        )
      )}
      {knowledge.isError || tools.isError ? (
        <span className="brain-tally-asks" title="The lessons or tools to approve could not be read">
          <b>—</b> to approve
        </span>
      ) : (
        proposed > 0 && (
          <span className="brain-tally-asks">
            <b>{proposed}</b> to approve
          </span>
        )
      )}
      {folders.isError ? (
        <span className="brain-tally-asks" title="The unfiled count could not be read">
          <b>—</b> unfiled
        </span>
      ) : (
        unfiled > 0 && (
          <span className="brain-tally-asks">
            <b>{unfiled}</b> unfiled
          </span>
        )
      )}
    </p>
  );
}

/** The item picked in the folder tree, in the same aside the List view uses. */
function BrainItemPanel({
  item,
  onItem,
  onClose,
}: {
  item?: string;
  onItem: (item: string) => void;
  onClose: () => void;
}) {
  const ref = parseItem(item);
  if (ref === null) return null;
  return (
    <aside className="brain-aside" aria-label="Selected">
      <div className="brain-aside-bar">
        <button type="button" className="brain-aside-close" onClick={onClose}>
          <X aria-hidden="true" size={14} strokeWidth={2} />
          Close
        </button>
      </div>
      <ItemPanel item={ref} onItem={onItem} />
    </aside>
  );
}

/** The save shortcut in the platform's own words: ⌘ Return on a Mac, Ctrl Enter elsewhere. */
const IS_MAC = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);

const VIEWS: readonly (readonly [BrainView, string])[] = [
  ["folders", "Folders"],
  ["list", "List"],
  ["graph", "Graph"],
  ["areas", "Principles"],
];

/** What goes back into the address: no empty keys, and the default view left out. */
function brainSearch(search: BrainSearch): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (search.capture !== undefined) out.capture = search.capture;
  if (search.view !== "folders") out.view = search.view;
  if (search.item !== undefined) out.item = search.item;
  // The area belongs to the areas view alone; leaving it must not leave the slug behind.
  if (search.area !== undefined && search.view === "areas") out.area = search.area;
  return out;
}

function useBrainSearch(): BrainSearch {
  return validateBrainSearch(useSearch({ strict: false }) as Record<string, unknown>);
}

/**
 * The capture box. Ctrl/Cmd+Enter saves; the box clears only once the daemon has answered, so a
 * refused note is still there to be sent again.
 */
function Capture({ hidden = false, onStamp }: { hidden?: boolean; onStamp?: () => void } = {}) {
  const create = useCreateNote();
  const [text, setText] = useState("");
  const [saved, setSaved] = useState(false);
  const areaRef = useRef<HTMLTextAreaElement>(null);
  const navigate = useNavigate();
  const { capture } = useBrainSearch();
  const consumedRef = useRef<number | undefined>(undefined);

  // The stamp is removed from the address as it is consumed, so a reload does not refocus; the
  // consumed value is remembered because clearing the address is itself a navigation. Only the
  // stamp goes: the view and the item it was opened with stay.
  useEffect(() => {
    if (capture === undefined || capture === consumedRef.current) return;
    consumedRef.current = capture;
    void navigate({
      to: "/brain",
      search: (prev: Record<string, unknown>) =>
        brainSearch({ ...validateBrainSearch(prev), capture: undefined }),
      replace: true,
    });
    onStamp?.();
    areaRef.current?.focus();
  }, [capture, navigate, onStamp]);

  const blank = text.trim() === "";
  const save = () => {
    if (blank || create.isPending) return;
    setSaved(false);
    create.mutate(
      { text, origin: "shell" },
      {
        onSuccess: () => {
          setText("");
          setSaved(true);
        },
      },
    );
  };

  return (
    <form
      className="brain-compose"
      hidden={hidden}
      aria-label="Capture"
      onSubmit={(event) => {
        event.preventDefault();
        save();
      }}
    >
      <label className="sr-only" htmlFor="brain-capture-text">
        Capture a note
      </label>
      <textarea
        id="brain-capture-text"
        ref={areaRef}
        className="brain-compose-input"
        rows={2}
        placeholder="Write it down…"
        title="A fact, a reminder, a loose end. No agent reads it until you teach it."
        value={text}
        aria-describedby="brain-capture-hint"
        onChange={(event) => {
          setText(event.target.value);
          setSaved(false);
        }}
        onKeyDown={(event) => {
          if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
            event.preventDefault();
            save();
          }
        }}
      />
      <div className="brain-compose-foot">
        {create.isError ? (
          <ErrorNote>the {DAEMON_NAME} is not responding: the note was not saved. Your text is still here: press Save to retry.</ErrorNote>
        ) : (
          <span className="brain-compose-hint" id="brain-capture-hint">
            <kbd>{IS_MAC ? "⌘" : "Ctrl"}</kbd> <kbd>{IS_MAC ? "Return" : "Enter"}</kbd> saves
          </span>
        )}
        <span className="sr-only" role="status">
          {saved ? "Note saved" : ""}
        </span>
        <Button type="submit" disabled={blank || create.isPending}>
          Save
        </Button>
      </div>
    </form>
  );
}

const EMPTY_KNOWLEDGE: Known[] = [];
const ALL_ARCHIVED: GFilters = { ...defaultGraphFilters(), showArchived: true };

/**
 * What the graph is drawn without, in words: only the notes graph failing is an error;
 * knowledge or the project roster missing just leaves their part out.
 */
function missingSentence(
  knowledge: { isError: boolean; data: unknown },
  projects: { isError: boolean; data: unknown },
): string | null {
  const parts: string[] = [];
  if (knowledge.isError) parts.push("knowledge is not responding, so its rows are not drawn");
  else if (knowledge.data === undefined) parts.push("knowledge is still loading, so its rows are not drawn yet");
  if (projects.isError) parts.push("the project roster is not responding, so projects show their ids");
  else if (projects.data === undefined) parts.push("the project roster is still loading, so projects show their ids");
  if (parts.length === 0) return null;
  const sentence = parts.join("; ");
  return `${sentence.charAt(0).toUpperCase()}${sentence.slice(1)}.`;
}

/**
 * The Graph side of the switch: filters and canvas on the left, the selected node on the right.
 *
 * A note is selected through `?item=`. Knowledge rows and entity nodes are selected in component
 * state until the knowledge panel exists; that selection belongs to the item it was made under, so
 * "back" to another item drops it.
 */
export function BrainGraphView({
  item,
  onItem,
  onClose,
}: {
  item?: string;
  onItem: (item: string) => void;
  onClose?: () => void;
}) {
  const [filters, setFilters] = useState<GFilters>(defaultGraphFilters);
  const [entity, setEntity] = useState<{ id: string; under: string | undefined } | null>(null);
  const [tool, setTool] = useState<GraphTool | null>(null);
  const { capture } = useBrainSearch();
  // A capture stamp (the global shortcut) opens the box at once; `onStamp` keeps it open after the
  // address has been cleaned.
  const captureOpen = tool === "capture" || capture !== undefined;
  const openCapture = useCallback(() => setTool("capture"), []);
  const [stage, setStage] = useState<HTMLDivElement | null>(null);
  const graph = useNotesGraph(filters.showArchived);
  const showSkeleton = useDelayedLoading(graph.data === undefined && !graph.isError);
  const knowledge = useKnowledge();
  const projects = useProjects();
  const themes = useGraphThemes();
  const folderTree = useFolderTree(filters.nodeKinds.has("folder"));
  const knownRows = knowledge.data ?? EMPTY_KNOWLEDGE;
  const projectRows = projects.data;
  const canvasHeight = useElementHeight(stage);

  const model = useMemo(
    () =>
      graph.data === undefined ? null : buildModel(graph.data, knownRows, projectRows, filters, themes, folderTree.data),
    [graph.data, knownRows, projectRows, filters, themes, folderTree.data],
  );

  const ref = parseItem(item);
  const selected =
    entity !== null && entity.under === item ? entity.id : ref !== null ? nodeIdOf(ref) : null;
  // A capture request has no graph node: it selects nothing there (nodeIdOf is null).
  const select = (nodeId: string) => {
    const picked = itemOfNode(nodeId);
    if (picked !== null) {
      setEntity(null);
      onItem(formatItem(picked));
    } else {
      setEntity({ id: nodeId, under: item });
    }
  };

  if (graph.isError)
    return (
      <StateView
        kind="error"
        title="The graph could not be read"
        detail={`The ${DAEMON_NAME} is not responding`}
        action={
          <Button variant="ghost" onClick={() => void graph.refetch()}>
            Retry
          </Button>
        }
      />
    );
  if (graph.data === undefined || model === null)
    return (
      <div className="brain-stage brain-stage-loading">
        {showSkeleton && <Skeleton label="Loading the graph" variant="block" height="100%" />}
      </div>
    );
  const missing = missingSentence(knowledge, projects);
  const drawerOpen = selected !== null || ref !== null;
  const close = () => {
    setEntity(null);
    onClose?.();
  };
  const toggle = (next: GraphTool) => setTool(tool === next ? null : next);

  return (
    <div ref={setStage} className={drawerOpen ? "brain-stage has-drawer" : "brain-stage"}>
      <ForceGraph model={model} selected={selected} onSelect={select} height={canvasHeight} fitRight={drawerOpen ? DRAWER_WIDTH_PX : 0} />

      <div className="brain-tools">
        <div className="brain-tools-bar" role="toolbar" aria-label="Graph tools">
          <ToolButton active={captureOpen} onClick={() => toggle("capture")}>
            Capture
          </ToolButton>
          <ToolButton active={tool === "review"} onClick={() => toggle("review")}>
            This week
          </ToolButton>
          <ToolButton active={tool === "filters"} onClick={() => toggle("filters")}>
            Filters
          </ToolButton>
        </div>
        {missing !== null && <Quiet compact says={missing} />}
        {/* Capture stays mounted while closed, so a half-written note survives closing the popover. */}
        <div className="brain-pop" hidden={!captureOpen}>
          <Capture hidden={!captureOpen} onStamp={openCapture} />
        </div>
        {tool === "review" && (
          <div className="brain-pop">
            <WeeklyReview onItem={onItem} />
          </div>
        )}
        {tool === "filters" && (
          <div className="brain-pop">
            <GraphFilters filters={filters} onFilters={setFilters} />
          </div>
        )}
      </div>

      <GraphLegend model={model} />

      <aside className="brain-drawer" aria-label="Selected" hidden={!drawerOpen}>
        <div className="brain-aside-bar">
          <button type="button" className="brain-aside-close" onClick={close}>
            <X aria-hidden="true" size={14} strokeWidth={2} />
            Close
          </button>
        </div>
        {ref?.kind === "knowledge" && entity?.under !== item ? (
          <KnowledgePanel key={ref.id} id={ref.id} onSelect={select} />
        ) : (
          <BrainPanel nodeId={selected} graph={graph.data} model={model} onSelect={select} />
        )}
      </aside>
    </div>
  );
}

type GraphTool = "capture" | "review" | "filters";

function ToolButton({ active, onClick, children }: { active: boolean; onClick: () => void; children: string }) {
  return (
    <button type="button" className="brain-tool" aria-pressed={active} onClick={onClick}>
      {children}
    </button>
  );
}

/**
 * The List side of the switch: the unified list, and beside it the aside. With nothing open the
 * aside holds what is asked of the owner — the daemon's questions and the lessons to approve — so
 * the list starts at the top of the page instead of under them; with an item open it holds that
 * item's panel, and Close (or Escape) gives the queue back. A knowledge row opens the knowledge
 * panel; a note opens the note panel, which reads the archived-inclusive notes graph.
 */
export function BrainListView({
  item,
  onItem,
  onClose,
}: {
  item?: string;
  onItem: (item: string) => void;
  onClose?: () => void;
}) {
  const ref = parseItem(item);
  const selected = ref === null ? undefined : formatItem(ref);
  const isOpen = ref !== null;
  const asked = useOpenCaptures();
  const knowledge = useKnowledge();
  const proposed = (knowledge.data ?? EMPTY_KNOWLEDGE).filter((row) => row.status === "proposed");
  const tools = useLoadoutTools("proposed");
  const toolsWaiting = Array.isArray(tools.data) ? tools.data.length : 0;
  const hasAsks = (asked.data?.length ?? 0) > 0 || proposed.length > 0 || toolsWaiting > 0;
  const queueFailed = asked.isError || knowledge.isError || tools.isError;

  useEffect(() => {
    if (!isOpen || onClose === undefined) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      // Escape in a field means "cancel this field" (it clears a search), never "close the item
      // I am writing an answer in".
      const target = event.target instanceof Element ? event.target : null;
      if (target?.closest("input, textarea, select, [contenteditable=''], [contenteditable='true']")) return;
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [isOpen, onClose]);

  return (
    <div className="brain-desk">
      <div className="brain-desk-main">
        <UnifiedList onSelect={onItem} selected={selected} />
      </div>
      <aside
        className={!isOpen && hasAsks ? "brain-aside brain-aside-asks" : "brain-aside"}
        aria-label={isOpen ? "Selected" : "For you"}
      >
        {ref !== null ? (
          <>
            {onClose !== undefined && (
              <div className="brain-aside-bar">
                <button type="button" className="brain-aside-close" onClick={onClose}>
                  <X aria-hidden="true" size={14} strokeWidth={2} />
                  Close
                </button>
              </div>
            )}
            <ItemPanel item={ref} onItem={onItem} />
          </>
        ) : hasAsks ? (
          <>
            <CapturesWaiting onSelect={onItem} selected={selected} />
            <WaitingPanel rows={proposed} />
            <ToolRequests />
            <AboutYou />
          </>
        ) : queueFailed ? (
          <ErrorNote
            onRetry={() => {
              void asked.refetch();
              void knowledge.refetch();
              void tools.refetch();
            }}
          >
            Part of what is asked of you could not be read, so an empty queue is not certain.
          </ErrorNote>
        ) : (
          <>
            <span title="Pick a row to read it whole, see what it links to, or teach it to the agent.">
              <StateView kind="empty" size="inline" title="Nothing open" />
            </span>
            <AboutYou />
          </>
        )}
      </aside>
    </div>
  );
}

/** Never smaller than this, whatever the stage measures (jsdom and a not-yet-laid-out box measure 0). */
const MIN_CANVAS_HEIGHT = 320;
/** The drawer is 23rem wide (brain.css); the graph fit keeps clear of it. */
const DRAWER_WIDTH_PX = 368;

/**
 * The canvas takes the height of the box the page gives it (everything under the header), so it
 * follows the window and the layout rather than a number of pixels. The canvas sets its own size
 * through the CSSOM (`ForceGraph`).
 */
function useElementHeight(element: HTMLElement | null): number {
  const [height, setHeight] = useState(MIN_CANVAS_HEIGHT);
  useEffect(() => {
    if (element === null) return;
    const measure = () => setHeight(Math.max(MIN_CANVAS_HEIGHT, Math.round(element.clientHeight)));
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, [element]);
  return height;
}

function ItemPanel({ item, onItem }: { item: ItemRef; onItem: (item: string) => void }) {
  const graph = useNotesGraph(true);
  const knowledge = useKnowledge();
  const projects = useProjects();
  const model = useMemo(
    () =>
      graph.data === undefined
        ? null
        : buildModel(graph.data, knowledge.data ?? EMPTY_KNOWLEDGE, projects.data, ALL_ARCHIVED),
    [graph.data, knowledge.data, projects.data],
  );
  const select = (nodeId: string) => {
    const picked = itemOfNode(nodeId);
    if (picked !== null) onItem(formatItem(picked));
  };
  if (item.kind === "capture") return <CapturePanel key={item.id} id={item.id} onSelect={onItem} />;
  if (item.kind === "knowledge") return <KnowledgePanel key={item.id} id={item.id} onSelect={select} />;
  if (graph.isError)
    return <ErrorNote onRetry={() => void graph.refetch()}>the {DAEMON_NAME} is not responding: the note is not known</ErrorNote>;
  if (graph.data === undefined || model === null) return <Skeleton label="Loading the note" lines={4} />;
  return <BrainPanel nodeId={nodeIdOf(item)} graph={graph.data} model={model} onSelect={select} />;
}
