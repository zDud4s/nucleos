// §spec mapa-do-projeto
import { useEffect, useId, useMemo, useState, type CSSProperties } from "react";
import { useProjectMap, useProjectSpecs, type ProjectMap } from "../data/project-map";
import { useMapFlows } from "../data/map-flows";
import { drawableLinks } from "../canvas/map-graphs";
import { Atlas, NotRead } from "./Atlas";
import { buildAtlas } from "./atlas-model";
import { AtlasLayers } from "./AtlasLayers";
import { StampsPanel } from "./StampsPanel";
import { ExtractSpec } from "./ExtractSpec";
import { JunctionPanel } from "./JunctionPanel";
import { DecisionsWaiting } from "./DecisionsWaiting";
import { TriagePanel } from "./TriagePanel";
import { ClassesView } from "./ClassesView";
import { SequenceView } from "./SequenceView";
import { StatesView } from "./StatesView";
import { MasterDiagram } from "../diagrams/master/MasterDiagram";
import { Button, ErrorNote, Skeleton, StaleNote, StatCard, Tip, relativeText } from "../ui";
import { DAEMON_NAME } from "../copy";
// The shared frame first, so this tab's own sheet always lands after it in the cascade.
import "../pages/workspace.css";
import "./mode-map.css";

/**
 * "What is in here, what did nobody ask for, and what did this project actually decide?"
 *
 * Two of the three layers are here, the join between them, and the two axes read over it: the
 * structure (derived off disk, always true); the intention (a model proposes decisions from a spec
 * and nothing enters the map without the owner answering line by line); the junction; the stamps
 * (what the owner said about each line and whether it is still true); and the triage (what a model
 * thought worth the owner's eyes). The evidence layer is not here, and the mode says so in words
 * rather than showing a map that looks complete and is not.
 *
 * **The junction, the stamps and the triage are three axes and never one reading.** They are three
 * panels with three headings, and no number on this screen decides how they combine: a silence is a
 * claim about the triager, a green is the owner's, and nothing here draws the two so they could be
 * mistaken for each other.
 *
 * **Five doors and not one column**, because stacked the mode scrolled past what you came for. The
 * row above them says how much is behind each.
 *
 * **What a door may not hide is the seam.** The junction, stamps and triage are counted over the same
 * partial reading the drawing is, so {@link Boundary} sits above the row, on screen whichever door
 * is open.
 *
 * **The panels read different questions, and one failing does not silence the others.** Structure
 * is derived by walking the folder; the specs are a folder listing; the pile is a table the daemon
 * answers without touching disk (`get_project_map_decisions` resolves the row and never the folder,
 * so a project whose folder has moved still has a pile). A map that could not be read leaves the
 * four doors that need it saying so, and leaves the fifth working.
 *
 * **The junction is not a fourth query.** `GET /projects/{id}/map` returns it flattened with the
 * structure, so it is drawn off the one query this mode holds; a query apiece would walk the same
 * tree four times per open and put four answers to one question on one screen.
 */

export interface ModeMapProps {
  projectId: string;
  /** `?view=` from a link: the tab to open on. Anything that is not a tab is ignored. */
  initialView?: string;
  /** `?entity=` from a link: whose state machine the States tab puts first. */
  entity?: string;
}

/** The tabs of the map, in the order they read: the drawing, then the decision layer, then the rest. */
const VIEWS = [
  "architecture",
  "layers",
  "specs",
  "junction",
  "stamps",
  "triage",
  "sequence",
  "unread",
  "states",
  "classes",
] as const;
type MapView = (typeof VIEWS)[number];

const VIEW_LABEL: Record<MapView, string> = {
  architecture: "Architecture",
  layers: "Layers",
  specs: "Specs",
  junction: "Junction",
  stamps: "Stamps",
  triage: "Triage",
  sequence: "Sequence",
  unread: "Not read",
  states: "States",
  classes: "Classes",
};

function linkedView(name: string | undefined): MapView {
  return VIEWS.find((view) => view === name) ?? "architecture";
}

export function ModeMap({ projectId, initialView, entity }: ModeMapProps) {
  const map = useProjectMap(projectId);
  /*
    Read here for the number on one tab, and by `ExtractSpec` for the picker behind it. Two
    readers of one query and not two queries: React Query answers both out of the same cache entry,
    so the number on the tab and the list behind it cannot disagree.
  */
  const specs = useProjectSpecs(projectId);
  const flows = useMapFlows(projectId);
  const [view, setView] = useState<MapView>(() => linkedView(initialView));
  // A second link followed while the map is already open moves the tab too.
  useEffect(() => {
    if (initialView !== undefined) setView(linkedView(initialView));
  }, [initialView, entity]);
  const readAgain = () => void map.refetch();
  const atlas = useMemo(
    () =>
      map.data === undefined
        ? undefined
        : buildAtlas(map.data.modules, map.data.imports, map.data.unread),
    [map.data],
  );

  /*
    One tab at a time, and the drawing first. Stacked, the drawing, the decision layer and the
    unread pile competed down one long column; as tabs the drawing gets the whole screen and each
    other question gets a page of its own.
  */
  return (
    <div className="ws-page ws-map">
      <header className="ws-map-head">
        <Lead data={map.data} failed={map.isError} />
        {map.data === undefined ? null : (
          <Reading
            data={map.data}
            updatedAt={map.dataUpdatedAt}
            reading={map.isFetching}
            failed={map.isError}
            onRead={readAgain}
          />
        )}
      </header>

      <Views
        view={view}
        onView={setView}
        data={map.data}
        specs={specs.data?.length ?? null}
        flows={flows.data?.flows.length ?? null}
        unread={atlas?.unreadFiles ?? null}
      />

      {view === "sequence" ? (
        // Needs no map data, so it still works when the map could not be read.
        <SequenceView projectId={projectId} />
      ) : view === "specs" ? (
        /*
          Two panels behind one tab, because they are the two ends of one loop: choosing what gets
          read, and answering what came back. Neither reads the map, which is why this tab still
          works on a project whose folder has moved.
        */
        <div className="ws-map-stack">
          {map.data !== undefined && map.data.junction.counts.decisions === 0 ? (
            // One quiet line: the empty state is not the news here, the spec to read is.
            <p className="ws-map-quiet" title="Only what you approve from a spec enters the map.">
              Nothing decided
            </p>
          ) : null}
          <ExtractSpec projectId={projectId} />
          <DecisionsWaiting projectId={projectId} />
        </div>
      ) : view === "states" ? (
        // The post-merge gate first ("is master OK" is the state question with a deadline), unless
        // a link asked for one entity's machine.
        <div className="ws-map-stack">
          {entity === undefined ? <MasterDiagram projectId={projectId} /> : null}
          <StatesView projectId={projectId} entity={entity} />
          {entity === undefined ? null : <MasterDiagram projectId={projectId} />}
        </div>
      ) : view === "classes" ? (
        <ClassesView projectId={projectId} modules={(map.data?.modules ?? []).map((m) => m.path)} />
      ) : map.isError && map.data === undefined ? (
        <ErrorNote onRetry={readAgain} retryLabel="Read it again">
          The {DAEMON_NAME} could not read this project&rsquo;s map: its folder may have moved.
        </ErrorNote>
      ) : map.data === undefined || atlas === undefined ? (
        <Skeleton label="Reading the project&rsquo;s tree" variant="cards" count={3} />
      ) : view === "architecture" ? (
        <Atlas data={map.data} atlas={atlas} />
      ) : view === "layers" ? (
        <AtlasLayers projectId={projectId} data={map.data} />
      ) : view === "unread" ? (
        <NotRead atlas={atlas} />
      ) : (
        <div className="ws-map-stack">
          <Decisions data={map.data} onOpen={setView} />
          <Derived projectId={projectId} view={view} data={map.data} />
        </div>
      )}

      {/*
        The absence is still said — a map that implies a layer it has not got is the false
        confidence this mode exists to cure — but once, quietly, and not under the canvas, which
        runs to the bottom of the window.
      */}
      {view === "architecture" || view === "layers" ? null : (
        <p className="ws-foot" title="Nothing here reads a test run or a gate.">
          No evidence layer
        </p>
      )}
    </div>
  );
}

/**
 * The one sentence the map leads with: how big the ground is, and how it holds together.
 */
function Lead({ data, failed }: { data: ProjectMap | undefined; failed: boolean }) {
  if (data === undefined) {
    return (
      <p className="font-display text-lg leading-snug text-text-muted">
        {failed ? "This map could not be read." : "Reading this project’s map…"}
      </p>
    );
  }
  const files = data.modules.length;
  const sides = new Set(data.modules.map((m) => `${m.path.split("/")[0]}\0${m.reader}`)).size;
  const routes = data.seam?.served.length ?? 0;
  const broken = data.seam?.unmatched.length ?? 0;
  const tone =
    files === 0
      ? "var(--text-muted)"
      : broken > 0
        ? "var(--tone-danger-fg)"
        : "var(--tone-active-fg)";

  return (
    <section
      aria-label="This project"
      className="ws-lead"
      style={{ "--ws-lead-tone": tone } as CSSProperties}
    >
      <p className="ws-lead-line">
        {files === 0
          ? "No code this map can read."
          : `${files} files in ${sides} ${sides === 1 ? "side" : "sides"}${
              routes > 0 && sides > 1 ? `, joined by ${routes} routes` : ""
            }.`}
        {broken > 0 ? ` ${broken} ${broken === 1 ? "call reaches" : "calls reach"} nothing.` : ""}
      </p>
    </section>
  );
}

/**
 * The header as four figures: stamped, part-way, never looked at, on your desk.
 *
 * Four cards and not one sentence because they are four different claims (only the first is the
 * owner's green, the third is debt and is meant to bother, the last asks for a hand). The numbers
 * are the núcleo's own tallies, never recounted here.
 *
 * With nothing approved there is nothing to count, and four noughts would read as a measurement:
 * the block says what it would take instead, and where to start.
 */
function Decisions({ data, onOpen }: { data: ProjectMap; onOpen: (view: MapView) => void }) {
  if (data.junction.counts.decisions === 0) {
    // One quiet line: the empty state is not the news here, the spec to read below it is.
    return (
      <p className="ws-map-quiet" title="Only what you approve from a spec enters the map.">
        Nothing decided
      </p>
    );
  }
  const { stamps, triage_counts: triage } = data;
  return (
    <div className="ws-cards">
      <StatCard
        label="Stamped"
        value={<span className="ws-verdict-settled">{stamps.settled}</span>}
        detail={<Tip name="About Stamped" tip="Still as you wanted." />}
      />
      <StatCard
        label="Part-way"
        value={<span className="ws-verdict-partial">{stamps.partial}</span>}
        detail={<Tip name="About Part-way" tip="Unfinished, and you said so." />}
      />
      <StatCard
        label="Never looked at"
        value={triage.unseen}
        detail={
          <Tip name="About Never looked at" tip="Debt, and meant to bother. History is never stamped." />
        }
      />
      <StatCard
        label="On your desk"
        value={
          triage.waiting > 0 ? (
            <button type="button" className="ws-lead-door" onClick={() => onOpen("stamps")}>
              {triage.waiting}
            </button>
          ) : (
            triage.waiting
          )
        }
        detail={
          <Tip name="About On your desk" tip="Stamps that lapsed, and what the triager flagged." />
        }
      />
    </div>
  );
}

/**
 * The row of doors, and the number on each.
 *
 * **A zero is drawn only where a zero was measured.** Like `JunctionPanel`, which refuses to draw a
 * grid of zeros on a project with no approved decision, a chip reading `Junction 0` would claim a
 * measurement. Until one decision is approved, those three doors carry an em dash (the app's mark
 * for a reading nobody took), with the reason on hover, as the button's description, and in full
 * behind the door.
 *
 * The specs door is not like them: a count of documents on disk is a real measurement even when
 * it is nought.
 *
 * **The current door is marked three ways at once**: the raised rung, the top ink, and
 * `.ui-current`'s 2px rule on the leading edge. A rung alone vanishes in the light theme, where
 * `--surface` and `--surface-raised` are the same white; the rule survives both themes.
 */
function Views({
  view,
  onView,
  data,
  specs,
  flows,
  unread,
}: {
  view: MapView;
  onView: (view: MapView) => void;
  data: ProjectMap | undefined;
  /** How many documents there are to read, or `null` while that listing is unanswered. */
  specs: number | null;
  /** How many flows the project declares, or `null` while that answer is unread. */
  flows: number | null;
  /** Files the map could not follow, or `null` while the map is unread. */
  unread: number | null;
}) {
  const said = useId();
  const approved = data?.junction.counts.decisions ?? 0;
  /* Nothing has been read against the code yet, so nothing counted over it is a measurement. */
  const layered = data !== undefined && approved > 0;

  const files = data?.modules.length ?? null;
  const counts: Record<MapView, { of: number | null; means: string }> = {
    architecture: {
      of: files,
      means: "The folders, and what leans on what.",
    },
    layers: {
      of: data?.layers?.violations.length ?? null,
      means: "The modules stacked by layer, and the imports that climb.",
    },
    unread: {
      of: unread,
      means: "Source in languages the map cannot follow.",
    },
    junction: {
      of: layered ? approved : null,
      means: layered
        ? `${approved} approved decision${approved === 1 ? "" : "s"} to read the structure against.`
        : "No decision has been approved yet, so there is nothing to read the structure against.",
    },
    stamps: {
      of: layered ? data.triage_counts.waiting : null,
      means: layered
        ? "Decisions on your desk: the stamps that lapsed, plus what the triager flagged."
        : "Nothing has been approved yet, so there is nothing to stamp.",
    },
    triage: {
      of: layered ? data.triage_counts.flagged : null,
      means: layered
        ? "Decisions a model looked at and asked for your eyes on."
        : "Nothing has been approved yet, so the triager has nothing to look at.",
    },
    sequence: {
      of: flows,
      means:
        flows === null
          ? "Still reading the declared flows."
          : `${flows} declared flow${flows === 1 ? "" : "s"}, each checked against the code.`,
    },
    specs: {
      of: specs,
      means:
        specs === null
          ? "Still looking for this project's documents."
          : `${specs} document${specs === 1 ? "" : "s"} a model could read decisions out of.`,
    },
    states: {
      of: null,
      means: "Lifecycles the code's UPDATE … SET status statements draw.",
    },
    classes: {
      of: null,
      means: "The structs, enums and traits a Rust file declares, with their fields and variants.",
    },
  };

  /*
    A door with nothing behind it is not drawn: three chips reading "—" were most of the row on a
    project with no decision, and said the same absence three times. The one you are behind stays.
  */
  const doors = VIEWS.filter(
    (candidate) =>
      candidate === "architecture" ||
      candidate === "layers" ||
      candidate === "specs" ||
      candidate === "states" ||
      candidate === "classes" ||
      candidate === view ||
      (counts[candidate].of ?? 0) > 0 ||
      (candidate !== "unread" && counts[candidate].of !== null),
  );

  return (
    <nav aria-label="Views of this map" className="ui-switch ws-map-tabs">
      {doors.map((candidate) => {
        const { of, means } = counts[candidate];
        const current = candidate === view;
        return (
          <button
            key={candidate}
            type="button"
            onClick={() => onView(candidate)}
            aria-current={current ? "true" : undefined}
            aria-describedby={`${said}-${candidate}`}
            title={means}
            className={
              current
                ? "ui-switch-seg ui-current inline-flex items-baseline gap-2 bg-surface-raised! text-text!"
                : "ui-switch-seg inline-flex items-baseline gap-2"
            }
          >
            {VIEW_LABEL[candidate]}
            {of === null ? (
              <>
                <span aria-hidden="true" className="font-mono text-text-faint">
                  —
                </span>
                <span className="sr-only">not measured</span>
              </>
            ) : (
              <span className="font-mono text-text-faint">{of}</span>
            )}
            <span id={`${said}-${candidate}`} hidden>
              {means}
            </span>
          </button>
        );
      })}
    </nav>
  );
}

/**
 * The line under the lead: what holds the files together, and when they were read.
 *
 * The size is metadata, not the hero: a project's size is not whether it is fine.
 *
 * **When the tree was read is printed.** The map is read on open and never polled (walking a
 * thousand files every few seconds is the wrong trade), so a map left open over lunch would
 * otherwise claim currency it does not have; reading it again is one press.
 *
 * It reports only what this half knows. Do not derive an "unclaimed modules" count here: the
 * junction owns that count, and a second derivation disagreed with it on one screen.
 */
function Reading({
  data,
  updatedAt,
  reading,
  failed,
  onRead,
}: {
  data: ProjectMap;
  /** react-query's `dataUpdatedAt`: when the tree was last read successfully. */
  updatedAt: number;
  reading: boolean;
  failed: boolean;
  onRead: () => void;
}) {
  const { modules, imports } = data;
  // Counted rather than taken from `imports.length`: this is the number of links the map would
  // actually draw, which drops any edge with an end it cannot find.
  const links = drawableLinks(modules, imports);

  return (
    <div className="flex flex-col gap-1">
      {/*
        One line of prose, and set as prose: no flex gap between its pieces (which put a wide gap
        before each "·"), and the time as words rather than `RelativeTime`'s mono, which is the
        face for a value the daemon wrote. "just now" is a phrase this line says, not an id.
        The exact time stays on hover and in `dateTime`.
      */}
      <p className="m-0 text-xs text-text-muted">
        {/* The file count is the lead's; repeating it here is what made the two disagree once. */}
        <span className="tabular-nums">{links}</span> import{links === 1 ? "" : "s"} between them
        {updatedAt > 0 ? (
          <>
            {" · read "}
            <time
              dateTime={new Date(updatedAt).toISOString()}
              title={new Date(updatedAt).toLocaleString()}
            >
              {relativeText(updatedAt, Date.now())}
            </time>
          </>
        ) : null}
        {" · "}
        <Button variant="quiet" onClick={onRead} disabled={reading}>
          {reading ? "Reading…" : "Read again"}
        </Button>
      </p>
      {failed ? <StaleNote dataUpdatedAt={updatedAt} /> : null}
    </div>
  );
}

/**
 * Everything the one map query answers, drawn one door at a time.
 *
 * Named for the query and not for a layer, because it draws four different things. Each of the four
 * reads this one answer rather than fetching its own (see the mode's header).
 */
function Derived({
  projectId,
  view,
  data,
}: {
  projectId: string;
  view: Exclude<MapView, "specs" | "architecture" | "layers" | "unread" | "states">;
  data: ProjectMap;
}) {
  const {
    modules,
    junction,
    standings,
    stamps,
    triage,
    triage_counts,
    git_would_not_answer,
    recency,
    last_triaged_at,
  } = data;

  if (view === "junction") {
    // The modules ride along so the panel can check its own "nobody asked for" pile against the
    // citations the sides above are counted from: two derivations of one fact, on one screen.
    return <JunctionPanel junction={junction} projectId={projectId} modules={modules} />;
  }

  if (view === "stamps") {
    /*
      The standings, §5.3's header and `git_would_not_answer` all come back on this same answer,
      flattened, which is why this panel has no query of its own.
    */
    return (
      <StampsPanel
        projectId={projectId}
        junction={junction}
        standings={standings}
        stamps={stamps}
        triage={triage}
        triageCounts={triage_counts}
        gitWouldNotAnswer={git_would_not_answer}
      />
    );
  }

  /*
    The third axis. It holds one query the map cannot serve: §6.2's silenced pile has a door of its
    own, because *sempre acessível* has to survive this map failing to read a folder.
  */
  return (
    <TriagePanel
      projectId={projectId}
      junction={junction}
      triage={triage}
      counts={triage_counts}
      recency={recency}
      lastTriagedAt={last_triaged_at}
    />
  );
}
