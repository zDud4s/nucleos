// §spec diagramas-vivos §7 piece B: the operation room. One surface in layers — the root scene (five
// stage circles and the Machine), what is inside a circle, one tree's metro — beside an explorer and
// the list of what waits on the owner. The address says which layer is shown.
import { useNavigate, useSearch } from "@tanstack/react-router";
import { useMemo, useState, type ReactNode } from "react";
import { Announcer } from "../fleet/Announcer";
import { FleetStoreContext, useFleetStream } from "../fleet/hooks";
import { FleetStore } from "../fleet/store";
import { staleMarks } from "../diagrams/alarms/model";
import { StaleAction } from "../diagrams/alarms/StaleAction";
import { Capacity } from "../diagrams/capacity/Capacity";
import { useOpsLive, useOpsSnapshot } from "../diagrams/common/useOps";
import { buildJourney, type Token } from "../diagrams/journey/model";
import { Explorer } from "../diagrams/root/Explorer";
import { buildRoot, isRootStage, type PendingItem, type RootNode } from "../diagrams/root/model";
import { RootScene, targetOf, type RootTarget } from "../diagrams/root/RootScene";
import { StageLayer } from "../diagrams/root/StageLayer";
import { Button } from "../ui";
import { PageHeader } from "../ui/PageHeader";
import { Tip } from "../ui/Tip";
import { AgentsLayer } from "./OperationAgents";
import { TreeLayer, TreesLayer, useLiveTrees, type LiveTrees } from "./OperationLayers";
import { NodeDrawer } from "./OperationNodeDrawer";
import { drawerOf, layerAbove, validateOperationSearch, type OperationSearch } from "./operationSearch";
import { OperationSurface } from "./OperationSurface";

/** Where D5 (capacity) mounts: the layer inside the Machine circle. */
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
  const journey = useMemo(() => buildJourney(snapshot, live.recent), [snapshot, live.recent]);
  // The daemon's stale/stuck mark; the shell decides no threshold.
  const marks = useMemo(() => staleMarks(snapshot), [snapshot]);
  const root = useMemo(() => buildRoot(journey, live.recent, marks), [journey, live.recent, marks]);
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

  // A root circle opens the layer under it: Build is the trees, Machine is capacity, the rest list their items.
  const openTarget = (target: RootTarget) => {
    if (target === "trees") return openTrees();
    if (target === "machine") return go({ layer: "machine" });
    go({ layer: "stage", stage: target.slice("stage:".length) });
  };
  const openCircle = (node: RootNode) => openTarget(targetOf(node.id));
  // Selection hook: an item opens the existing drawer when it names a run or a job, else its circle.
  const selectToken = (token: Token, circle: RootNode["id"] | null) => {
    if (token.kind === "run") return openNode(`daemon:run-${token.id}`);
    if (token.kind === "job" && /^\d+$/.test(token.id)) {
      const { node: _node, ...rest } = search;
      return to({ ...rest, job: Number(token.id) });
    }
    if (circle !== null) return openTarget(targetOf(circle));
    void navigate({ to: "/waiting" });
  };
  const openPending = (item: PendingItem) => selectToken(item.token, item.stage);

  const enterAt = (target: Element) => {
    const tree = target.closest("[data-enter]")?.getAttribute("data-enter");
    if (tree) return () => openTree(tree);
    const layer = target.closest("[data-open-layer]")?.getAttribute("data-open-layer");
    if (above === null && layer) return () => openTarget(layer as RootTarget);
    return null;
  };

  const stage = search.layer === "stage" && search.stage !== undefined && isRootStage(search.stage) ? search.stage : null;
  const stageNode = stage === null ? null : (root.nodes.find((n) => n.id === stage) ?? null);
  const current: string | null =
    search.tree !== undefined || search.layer === "trees" ? "build" : search.layer === "machine" ? "machine" : stage;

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
      <div className="root-room">
        <Explorer
          model={root}
          current={current}
          onSystem={() => go({})}
          onOpen={openCircle}
          onSelect={selectToken}
          onPending={openPending}
          renderAction={(item) => <StaleAction item={item} onOpen={openPending} />}
        />
        <div className="root-main">
          <OperationSurface
            layerKey={search.tree ?? (stage !== null ? `stage:${stage}` : search.layer) ?? "system"}
            depth={depth}
            onUp={above === null ? null : () => go(above)}
            enterAt={enterAt}
          >
            {above === null ? (
              <RootScene model={root} onOpen={openTarget} />
            ) : search.layer === "machine" && search.tree === undefined ? (
              <CapacitySlot>
                <Capacity snapshot={snapshot} recent={live.recent} store={live.store} />
              </CapacitySlot>
            ) : search.layer === "stage" && search.tree === undefined ? (
              stageNode === null ? (
                <p className="text-sm text-text-faint">Unknown stage.</p>
              ) : (
                <StageLayer node={stageNode} onSelect={(token) => selectToken(token, stageNode.id)} marks={marks} />
              )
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
        </div>
      </div>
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

function layerName(search: OperationSearch): string {
  if (search.layer === "agents") return "Agents";
  if (search.layer === "machine") return "Machine";
  if (search.layer === "stage") {
    return search.stage === undefined ? "Stage" : search.stage.charAt(0).toUpperCase() + search.stage.slice(1);
  }
  return "Trees";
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
        <span aria-current="page">{layerName(search)}</span>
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
