// §spec diagramas-vivos D1 + D5: the operation page. One surface in layers — the system, the trees,
// one tree's metro — and the address says which one is shown.
import { useNavigate, useSearch } from "@tanstack/react-router";
import { useState, type ReactNode } from "react";
import { useProjects } from "../data/system";
import { Announcer } from "../fleet/Announcer";
import { FleetStoreContext, useFleetStream } from "../fleet/hooks";
import { FleetStore } from "../fleet/store";
import { Capacity } from "../diagrams/capacity/Capacity";
import { useOpsLive, useOpsSnapshot } from "../diagrams/common/useOps";
import { JourneyStrip } from "../diagrams/journey/JourneyStrip";
import { STAGES, type StageId } from "../diagrams/journey/model";
import { Button } from "../ui";
import { PageHeader } from "../ui/PageHeader";
import { Tip } from "../ui/Tip";
import { AgentsLayer } from "./OperationAgents";
import { TreeLayer, TreesLayer, useLiveTrees, type LiveTrees } from "./OperationLayers";
import { NodeDrawer } from "./OperationNodeDrawer";
import { drawerOf, layerAbove, validateOperationSearch, type OperationSearch } from "./operationSearch";
import { OperationSurface } from "./OperationSurface";

/** The stage with a layer beneath it: its items are the trees. */
const TREES_STAGE: StageId = "work";

/** Where D5 (capacity) mounts; its own branch passes the content. */
export function CapacitySlot({ children }: { children?: ReactNode }) {
  return (
    <section aria-label="capacity" data-slot="capacity">
      {children}
    </section>
  );
}

export function Operation() {
  const live = useOpsLive();
  // The fetched snapshot covers the moment before the stream's first frame.
  const fetched = useOpsSnapshot();
  const snapshot = live.snapshot ?? fetched.snapshot;
  const projects = useProjects().data ?? [];
  const project = projects.find((p) => p.project_id === "nucleos") ?? projects[0];
  const navigate = useNavigate();
  const search = validateOperationSearch(useSearch({ strict: false }) as Record<string, unknown>);
  const above = layerAbove(search);

  // The agent sessions: read only while the agents layer or the drawer shows them.
  const [fleet] = useState(() => new FleetStore());
  const drawer = drawerOf(search);
  const drawerOpen = drawer.node !== undefined || drawer.job !== undefined;

  const to = (next: OperationSearch) => void navigate({ to: "/operation", search: next as never });
  // Moving between layers leaves the drawer as it is.
  const go = (layer: OperationSearch) => to({ ...layer, ...drawer });
  const openNode = (node: string) => {
    const { job: _job, ...rest } = search;
    to({ ...rest, node });
  };
  const closeNode = () => {
    const { node: _node, job: _job, ...rest } = search;
    to(rest);
  };
  const openAgents = () => go({ layer: "agents" });
  const filterAgents = (project: string | undefined) =>
    go(project === undefined ? { layer: "agents" } : { layer: "agents", project });
  const openTrees = () => go({ layer: "trees" });
  const openTree = (tree: string) => go(search.project === undefined ? { tree } : { tree, project: search.project });
  const filterTrees = (project: string | undefined) =>
    go(project === undefined ? { layer: "trees" } : { layer: "trees", project });

  // A stage with nothing beneath it on this surface still leads to its states on the project map.
  const openStage = (id: StageId) => {
    if (id === TREES_STAGE) return openTrees();
    const stage = STAGES.find((s) => s.id === id);
    if (project === undefined || stage === undefined) {
      void navigate({ to: "/projects" });
      return;
    }
    void navigate({
      to: "/projects/$projectId/$view",
      params: { projectId: project.project_id, view: "map" },
      // The route's own validator keeps `view` and `entity` (router.tsx).
      search: { view: "states", entity: stage.entity } as never,
    });
  };

  const enterAt = (target: Element) => {
    const tree = target.closest("[data-enter]")?.getAttribute("data-enter");
    if (tree) return () => openTree(tree);
    if (above === null && target.closest(`[data-stage="${TREES_STAGE}"]`) !== null) return openTrees;
    return null;
  };

  const depth = search.tree !== undefined ? 2 : search.layer !== undefined ? 1 : 0;
  const agents = search.layer === "agents" && search.tree === undefined;

  return (
    <FleetStoreContext.Provider value={fleet}>
      {(agents || drawerOpen) && <FleetFeed store={fleet} />}
      <PageHeader
        title="Operação"
        actions={
          agents ? undefined : (
            <Button variant="ghost" onClick={openAgents}>
              Agents
            </Button>
          )
        }
      />
      <Layers search={search} go={go} seq={live.seq} />
      <OperationSurface
        layerKey={search.tree ?? search.layer ?? "system"}
        depth={depth}
        onUp={above === null ? null : () => go(above)}
        enterAt={enterAt}
      >
        {above === null ? (
          <>
            <JourneyStrip
              snapshot={snapshot}
              recent={live.recent}
              store={live.store}
              // Never reached: `onSelectStage` takes every stage click.
              onOpenStage={(stage) => openStage(stage.id)}
              onSelectStage={openStage}
              onOpenAwaiting={() => void navigate({ to: "/waiting" })}
            />
            <CapacitySlot>
              <Capacity snapshot={snapshot} recent={live.recent} store={live.store} />
            </CapacitySlot>
          </>
        ) : agents ? (
          <AgentsLayer project={search.project} onProject={filterAgents} onOpen={openNode} />
        ) : (
          <Deeper seq={live.seq}>
            {(trees) =>
              search.tree === undefined ? (
                <TreesLayer trees={trees} onOpen={openTree} project={search.project} onProject={filterTrees} />
              ) : (
                <TreeLayer treeId={search.tree} trees={trees} store={live.store} />
              )
            }
          </Deeper>
        )}
      </OperationSurface>
      {drawerOpen && <NodeDrawer node={drawer.node} job={drawer.job} onOpen={openNode} onClose={closeNode} />}
    </FleetStoreContext.Provider>
  );
}

/** Feeds the fleet store while something shows it, and says its state changes aloud. */
function FleetFeed({ store }: { store: FleetStore }) {
  useFleetStream(store);
  return <Announcer />;
}

/** Reads the trees only below the system layer. */
function Deeper({ seq, children }: { seq: number; children: (trees: LiveTrees) => ReactNode }) {
  return <>{children(useLiveTrees(seq))}</>;
}

interface LayersProps {
  search: OperationSearch;
  go: (layer: OperationSearch) => void;
  seq: number;
}

/** Where you are, and the way back. The system layer has nothing to say. */
function Layers({ search, go, seq }: LayersProps) {
  if (layerAbove(search) === null) return null;
  return (
    <nav aria-label="Layers" className="mb-3 flex items-center gap-2 text-sm">
      <button type="button" onClick={() => go({})}>
        System
      </button>
      <span aria-hidden="true">/</span>
      {search.tree === undefined ? (
        <span aria-current="page">{search.layer === "agents" ? "Agents" : "Trees"}</span>
      ) : (
        <>
          <button type="button" onClick={() => go(layerAbove(search) ?? { layer: "trees" })}>
            Trees
          </button>
          <span aria-hidden="true">/</span>
          <Deeper seq={seq}>
            {(trees) => (
              <span aria-current="page">{trees.data?.find((t) => t.id === search.tree)?.title ?? search.tree}</span>
            )}
          </Deeper>
        </>
      )}
      <Tip tip="Click or zoom into a node to open it. Esc, Backspace, double-click on empty space or zoom out goes up." name="Moving between layers" />
    </nav>
  );
}
