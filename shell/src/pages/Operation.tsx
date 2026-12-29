// §spec diagramas-vivos §7: the operation page. Bare, it is the living logo; with a layer in the address it
// is the operation room, whose root is the camadas v18 System scene (five stage circles in a row of
// flow, the Machine apart), each circle opening onto its items, inside the prototype's chrome
// (explorer, detail pane, log). The address says which is shown.
import { useNavigate, useSearch } from "@tanstack/react-router";
import { useEffect, useMemo, useRef, useState } from "react";
import { Announcer } from "../fleet/Announcer";
import { FleetStoreContext, useFleetStream } from "../fleet/hooks";
import { FleetStore } from "../fleet/store";
import { staleMarks } from "../diagrams/alarms/model";
import { buildLanes } from "../diagrams/capacity/model";
import { useCapacitySources } from "../diagrams/capacity/useCapacitySources";
import { useOpsLive, useOpsSnapshot } from "../diagrams/common/useOps";
import { buildJourney, formatAge, stageForName, type Token } from "../diagrams/journey/model";
import { buildRoot, isRootStage, rootStageOf, type PendingItem, type RootNode } from "../diagrams/root/model";
import { Room, type KV } from "../diagrams/room/Room";
import { metroLane, metroScene } from "../diagrams/room/metro";
import { afterOf, exTrees, openTrees, sceneBuild, toMetroTree, waitOf } from "../diagrams/room/treeScene";
import { useLiveTree } from "../diagrams/room/useTreeRoom";
import { useTreeJobs } from "../diagrams/tree/data";
import { BriefingPanel } from "../app/BriefingPanel";
import { composeCost } from "../data/trees";
import { sceneMachine, sceneRoot, sceneStage, tokenKey } from "../diagrams/room/scenes";
import { Button, ErrorNote } from "../ui";
import { AgentsLayer } from "./OperationAgents";
import { DiffModal, ProjectFilter, useLiveTrees } from "./OperationLayers";
import { TreeDecision, TreePane } from "./OperationTree";
import { NodeDrawer } from "./OperationNodeDrawer";
import { LivingHome } from "./OperationLiving";
import { NO_PROJECT, drawerOf, isLiving, layerAbove, validateOperationSearch, type OperationSearch } from "./operationSearch";

/** Each of the two reads the daemon only while it is the one shown. */
export function Operation() {
  const search = validateOperationSearch(useSearch({ strict: false }) as Record<string, unknown>);
  return isLiving(search) ? <LivingHome search={search} /> : <OperationRoom />;
}

function OperationRoom() {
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
  const [paused, setPaused] = useState(false);
  const [unfolded, setUnfolded] = useState<string | null>(null);
  const [briefing, setBriefing] = useState(false);
  const [diff, setDiff] = useState<string | null>(null);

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
  const filterAgents = (project: string | undefined) =>
    go(project === undefined ? { layer: "agents" } : { layer: "agents", project });
  const filter = search.project === undefined ? {} : { project: search.project };
  const filterTrees = (project: string | undefined) =>
    go(project === undefined ? { layer: "trees" } : { layer: "trees", project });

  // Build is the trees: a path in the room is `[]`, `[stage]`, `["machine"]`, `["build", tree]` or `["build", tree, branch]`.
  const openPath = (path: string[]) => {
    if (path.length === 0) return go({});
    if (path[0] === "machine") return go({ layer: "machine" });
    if (path[0] === "build") {
      if (path.length === 1) return go({ layer: "trees", ...filter });
      return go({ tree: path[1], ...(path[2] === undefined ? {} : { branch: path[2] }), ...filter });
    }
    go({ layer: "stage", stage: path[0] });
  };
  // An item opens the existing drawer when it names a run or a job, else its circle.
  const selectToken = (token: Token, circle: PendingItem["stage"]) => {
    if (token.kind === "run") return openNode(`daemon:run-${token.id}`);
    if (token.kind === "job" && /^\d+$/.test(token.id)) {
      const { node: _node, ...rest } = search;
      return to({ ...rest, job: Number(token.id) });
    }
    if (circle !== null) return openPath([circle]);
    void navigate({ to: "/waiting" });
  };
  const openPending = (item: PendingItem) => selectToken(item.token, item.stage);

  const stage = search.layer === "stage" && search.stage !== undefined && isRootStage(search.stage) ? search.stage : null;
  const buildLayer = search.layer === "trees" || search.tree !== undefined || stage === "build";
  const stageNode: RootNode | null = stage === null || buildLayer ? null : (root.nodes.find((n) => n.id === stage) ?? null);
  const machine = search.layer === "machine" && search.tree === undefined;
  const agents = search.layer === "agents" && search.tree === undefined;

  const capacity = useCapacitySources();
  const lanes = useMemo(() => buildLanes(snapshot, live.recent, capacity.priorities), [snapshot, live.recent, capacity.priorities]);

  // The trees, read only while Build is open.
  const trees = useLiveTrees(live.seq, true);
  const all = useMemo(() => trees.data ?? [], [trees.data]);
  const { jobs, failed } = useTreeJobs(all.map((t) => t.id));
  const projectOf = (id: string) => {
    const job = jobs.get(id);
    return job === undefined ? undefined : (job.project_id ?? NO_PROJECT);
  };
  const projects = [...new Set(all.map((t) => projectOf(t.id)).filter((x): x is string => x !== undefined))].sort(
    (a, b) => Number(a === NO_PROJECT) - Number(b === NO_PROJECT) || a.localeCompare(b),
  );
  if (search.project !== undefined && !projects.includes(search.project)) projects.push(search.project);
  const shown = search.project === undefined ? all : all.filter((t) => projectOf(t.id) === search.project);
  const tree = search.tree === undefined ? undefined : all.find((t) => t.id === search.tree);
  const liveTree = useLiveTree(search.tree ?? null, live.seq);
  // The metro's ages move with the clock.
  const [clock, setClock] = useState(() => Date.now());
  useEffect(() => {
    if (!buildLayer) return;
    const t = setInterval(() => setClock(Date.now()), 20000);
    return () => clearInterval(t);
  }, [buildLayer]);

  const path: string[] = machine
    ? ["machine"]
    : buildLayer
      ? ["build", ...(search.tree === undefined ? [] : [search.tree]), ...(search.branch === undefined ? [] : [search.branch])]
      : stageNode !== null
        ? [stageNode.id]
        : [];
  const names = machine
    ? ["Machine"]
    : buildLayer
      ? ["Build", ...(search.tree === undefined ? [] : [tree?.title ?? search.tree]), ...(search.branch === undefined ? [] : [search.branch])]
      : stageNode !== null
        ? [stageNode.label]
        : agents
          ? ["Agents"]
          : [];

  const metro = useMemo(
    () => (liveTree.data === null ? null : toMetroTree(liveTree.data.job, liveTree.data.model, clock)),
    [liveTree.data, clock],
  );
  const branchNode = search.branch === undefined ? undefined : liveTree.data?.model.find((n) => n.branch?.name === search.branch);

  const here = path.join("/");
  useEffect(() => setUnfolded(null), [here]);
  const scene = useMemo(() => {
    if (machine) return sceneMachine(lanes, capacity.heavy);
    if (buildLayer) {
      if (search.tree === undefined) return sceneBuild(shown, jobs);
      if (metro === null) return null;
      const it = { id: search.tree, stage: "build", name: tree?.title ?? "" };
      if (search.branch === undefined) return metroScene(it, metro, clock);
      const m = metro.nodes.find((n) => n.id === search.branch);
      if (m === undefined || branchNode === undefined) return metroScene(it, metro, clock);
      const wait = waitOf(branchNode, m.name);
      return {
        ...metroLane({ it, pre: "bh-", hist: m.hist, opts: wait, scope: `${it.id}/${m.id}`, ps: ["build", it.id, m.id].join("/"), ctx: false, jobs: [] }, clock),
        lvl: "branch",
      };
    }
    if (stageNode !== null) return sceneStage(stageNode, root.verdict, unfolded === here, marks);
    return sceneRoot(root);
  }, [machine, buildLayer, lanes, capacity.heavy, shown, jobs, metro, search.tree, search.branch, tree?.title, branchNode, clock, stageNode, root, unfolded, here, marks]);

  // One comet per real transition between two circles, once.
  const seen = useRef(live.seq);
  const [fire, setFire] = useState<string[]>([]);
  useEffect(() => {
    const fresh = live.recent.filter((t) => t.seq > seen.current);
    seen.current = Math.max(seen.current, ...live.recent.map((t) => t.seq));
    const circle = (name: string | null) => {
      const id = stageForName(name);
      return id === null ? null : rootStageOf(id);
    };
    const keys = fresh.flatMap((t) => {
      const a = circle(t.from);
      const b = circle(t.to);
      return a !== null && b !== null ? [`e-${a}${b}`] : [];
    });
    if (keys.length > 0) setFire(keys);
  }, [live.recent]);

  const merged = (liveTree.data?.job ? Object.values(liveTree.data.job.manifest.branches) : []).filter((b) => b.state === "merged" || b.state === "done").length;
  const facts: KV = machine
    ? [
        ["running", lanes.verify.running.length + lanes.merge.running.length],
        ["queued", lanes.verify.queued.length + lanes.merge.queued.length],
        ...(capacity.heavy === null ? [] : ([["slots", `${capacity.heavy.occupied}/${capacity.heavy.total}`]] as KV)),
      ]
    : buildLayer && search.branch !== undefined && branchNode?.branch
      ? [
          ["state", branchNode.branch.state],
          ["ladder", branchNode.ladder === null ? "—" : `${branchNode.ladder.fixes}/${branchNode.ladder.fix_cap}`],
          ["steps", metro?.nodes.find((n) => n.id === search.branch)?.hist.length ?? 0],
        ]
      : buildLayer && tree !== undefined
        ? [
            ["state", tree.waiting === null ? tree.state : "waiting for you"],
            ["branches", tree.branches.length],
            ["merged", merged],
            ["cost", composeCost(tree.cost)],
            ...(liveTree.data?.job.project_id ? ([["project", liveTree.data.job.project_id]] as KV) : []),
          ]
        : buildLayer
          ? [
              ["trees", openTrees(shown).length],
              ["waiting",shown.filter((t) => t.waiting !== null).length],
              ["held", openTrees(shown).filter((t) => afterOf(jobs.get(t.id)) !== null).length],
            ]
          : stageNode !== null
            ? [
                ["items", stageNode.count],
                ["waiting",stageNode.waiting],
                ["oldest", stageNode.oldestAgeS === null ? "—" : formatAge(stageNode.oldestAgeS)],
              ]
            : [
                ["in flight", root.nodes.filter((n) => n.id !== "inbox").reduce((n, x) => n + x.count, 0)],
                ["waiting",root.pending.length],
                ["master", root.verdict],
                ["machine", root.machine.count],
              ];

  const surface = agents ? <AgentsLayer project={search.project} onProject={filterAgents} onOpen={openNode} /> : undefined;
  const loadError = buildLayer && (trees.isError || failed || liveTree.error) ? <ErrorNote>The trees could not be read.</ErrorNote> : null;

  return (
    <FleetStoreContext.Provider value={fleet}>
      {(agents || drawerOpen) && <FleetFeed store={fleet} />}
      <Room
        model={root}
        recent={live.recent}
        seq={live.seq}
        buildKids={exTrees(all, jobs)}
        path={path}
        names={names}
        scene={scene}
        facts={facts}
        paused={paused}
        onPause={setPaused}
        fire={fire}
        onGo={(target) => {
          if (target.length === 2 && target[0] !== "build") {
            const token = root.nodes.flatMap((n) => n.tokens).find((t) => tokenKey(t) === target[1]);
            if (token !== undefined) return selectToken(token, target[0] as PendingItem["stage"]);
          }
          openPath(target);
        }}
        onUp={() => (above === null ? undefined : go(above))}
        onUnfold={() => setUnfolded(here)}
        onOpenPath={openPath}
        onToken={selectToken}
        onPending={openPending}
        onAnswer={(waitKey) => {
          const hit = root.pending.find((x) => tokenKey(x.token) === waitKey);
          if (hit !== undefined) openPending(hit);
        }}
        actions={
          <>
            {buildLayer && <ProjectFilter options={projects} project={search.project} onProject={filterTrees} />}
            {buildLayer && (
              <Button variant="ghost" onClick={() => setBriefing(true)}>
                Briefing
              </Button>
            )}
            <Button variant="ghost" onClick={() => go({ layer: "trees" })}>
              Trees
            </Button>
            <Button variant="ghost" onClick={() => go({ layer: "agents" })}>
              Agents
            </Button>
          </>
        }
        surface={surface}
        detail={
          <>
            {loadError}
            {tree !== undefined && search.branch === undefined ? <TreePane tree={tree} onViewDiff={setDiff} /> : null}
            {tree?.waiting != null && search.branch !== undefined && tree.waiting.branch === search.branch ? (
              <TreeDecision key={tree.waiting.decision_id} title={tree.title} waiting={tree.waiting} onViewDiff={setDiff} />
            ) : null}
            {tree !== undefined && branchNode?.branch ? (
              <button type="button" className="btn" onClick={() => setDiff(branchNode.branch?.name ?? null)}>
                Diff
              </button>
            ) : null}
          </>
        }
        pane={
          drawerOpen ? <NodeDrawer node={drawer.node} job={drawer.job} onOpen={openNode} onClose={closeNode} /> : undefined
        }
      />
      <BriefingPanel open={briefing} onOpenChange={setBriefing} />
      {tree !== undefined && <DiffModal treeId={tree.id} branch={diff} onClose={() => setDiff(null)} />}
    </FleetStoreContext.Provider>
  );
}

/** Feeds the fleet store while something shows it, and says its state changes aloud. */
function FleetFeed({ store }: { store: FleetStore }) {
  useFleetStream(store);
  return <Announcer />;
}
