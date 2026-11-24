import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { Announcer } from "../fleet/Announcer";
import { FleetStoreContext, useFailedReconnects, useFleetStore, useFleetStream, useLayoutVersion } from "../fleet/hooks";
import { layoutForest, pathToRoot } from "../fleet/layout";
import { UNREACHABLE_AFTER } from "../fleet/limits";
import { FleetStore } from "../fleet/store";
import { FleetCanvas } from "../fleet/Surface";
import { TopBar } from "../fleet/TopBar";
import { TranscriptPanel } from "../fleet/TranscriptPanel";
import { FleetUiContext, type FleetUi } from "../fleet/ui-context";
import { Link } from "@tanstack/react-router";
import { Button, PageHeader, Skeleton, StateView, useDelayedLoading, usePaletteGroup } from "../ui";
import { usePageKeys } from "../project/pageKeys";
import "./fleet.css";

const NONE: ReadonlySet<string> = new Set();

/**
 * The fleet: every agent that is working or waiting for you, as a tree you can watch.
 *
 * Roots are chat sessions, daemon jobs and runs; their children are the subagents and delegated
 * workers under them, whatever harness runs them. The page is a shell around a store that the
 * daemon's `GET /fleet/live` stream feeds (see `fleet/`): it owns the view state (filters, the
 * selected node, the open panel, which done groups are open) and nothing about any node.
 */
export function Fleet() {
  const [store] = useState(() => new FleetStore());
  useFleetStream(store);
  return (
    <FleetStoreContext.Provider value={store}>
      <FleetScreen />
    </FleetStoreContext.Provider>
  );
}

function FleetScreen() {
  "use no memo"; // the compiler drops `version`, which only appears in dependency arrays, and caches the mutable store reads
  const store = useFleetStore();
  const version = useLayoutVersion();
  const received = useSyncExternalStore(store.subscribeLayout, store.hasSnapshot);
  const failedReconnects = useFailedReconnects();
  const showSkeleton = useDelayedLoading(!received);

  const [project, setProject] = useState<string | null>(null);
  const [onlyActive, setOnlyActive] = useState(false);
  const [follow, setFollow] = useState(false);
  const [fitSignal, setFitSignal] = useState(0);
  const [selected, setSelected] = useState<string | null>(null);
  const [panel, setPanel] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(NONE);

  const ui = useMemo<FleetUi>(
    () => ({
      // `version` re-derives the path when a parent edge changes; the store itself is mutable.
      path: selected === null ? NONE : pathToRoot((id) => store.getEntry(id)?.node.parent_id, selected),
      openPanel: setPanel,
      select: setSelected,
      toggleGroup: (parentId) =>
        setExpanded((previous) => {
          const next = new Set(previous);
          if (!next.delete(parentId)) next.add(parentId);
          return next;
        }),
    }),
    [store, selected, version],
  );

  // A selection or a panel whose node the store has dropped (retention) is closed, not left dangling.
  useEffect(() => {
    if (!received) return;
    if (selected !== null && store.getEntry(selected) === undefined) setSelected(null);
    if (panel !== null && store.getEntry(panel) === undefined) setPanel(null);
  }, [store, received, version, selected, panel]);

  // #3/#4: the TopBar's three verbs in the palette, with the keys they print.
  const fit = () => setFitSignal((n) => n + 1);
  const toggleFollow = () => setFollow((v) => !v);
  const toggleActive = () => setOnlyActive((v) => !v);
  usePaletteGroup({
    id: "fleet-actions",
    heading: "Quick actions",
    items: [
      { id: "fleet-fit", label: "Fit the view", match: "fit view zoom", shortcut: "F", run: fit },
      { id: "fleet-follow", label: "Follow the activity", match: "follow activity", shortcut: "L", run: toggleFollow },
      { id: "fleet-active", label: "Only what is running", match: "only active running", shortcut: "A", run: toggleActive },
    ],
  });
  usePageKeys({ f: fit, l: toggleFollow, a: toggleActive });

  // Empty means "the canvas would draw nothing", by the same filters the layout applies.
  const { nothing, filtered } = useMemo(() => {
    const nodes = store.nodes();
    if (nodes.length === 0) return { nothing: true, filtered: false };
    if (project === null && !onlyActive) return { nothing: false, filtered: false };
    const drawn = layoutForest(nodes, { size: "terminal", onlyActive, project, expanded: NONE });
    return { nothing: drawn.nodes.length === 0, filtered: project !== null };
  }, [store, version, onlyActive, project]);

  return (
    <FleetUiContext.Provider value={ui}>
      <PageHeader
        title="Fleet"
        actions={
          <TopBar
            project={project}
            onProject={setProject}
            onlyActive={onlyActive}
            onOnlyActive={setOnlyActive}
            follow={follow}
            onFollow={setFollow}
            onFit={() => setFitSignal((n) => n + 1)}
          />
        }
      />
      <div className="fleet-stage">
        {!received ? (
          <>
            {showSkeleton && <Skeleton label="Loading the fleet" variant="card" />}
            {failedReconnects >= UNREACHABLE_AFTER && (
              <div className="fleet-note">
                <StateView kind="error" size="inline" title="Can't reach the fleet stream, retrying" />
              </div>
            )}
          </>
        ) : nothing ? (
          <div className="fleet-empty">
            {filtered ? (
              <StateView
                kind="empty"
                title="Nothing matches this project"
                action={
                  <Button variant="ghost" onClick={() => setProject(null)}>
                    Show all projects
                  </Button>
                }
              />
            ) : (
              <StateView
                kind="empty"
                title="Nothing is running"
                action={<Link to="/runs">Open Runs</Link>}
              />
            )}
          </div>
        ) : (
          <FleetCanvas project={project} onlyActive={onlyActive} expanded={expanded} follow={follow} fitSignal={fitSignal} />
        )}
        {panel !== null && <TranscriptPanel key={panel} id={panel} onClose={() => setPanel(null)} />}
      </div>
      <Announcer />
    </FleetUiContext.Provider>
  );
}
