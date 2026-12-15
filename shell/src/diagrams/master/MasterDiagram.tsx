/**
 * D4 "Master": is master OK, and if not, what is the system doing about it? The state machine the
 * code declares with the current state lit, the commits from the last green to the tip with their
 * probes, and the incident ticket with whoever holds it.
 */
import { useEffect, useMemo, useRef } from "react";
import { useProjectStates } from "../../data/project-states";
import { useProjectRules } from "../../data/projects";
import { Tip } from "../../ui/Tip";
import { DvRoot, StaleBadge, isSkeletonStale, useOpsLive } from "../common";
import { CommitStrip } from "./CommitStrip";
import { MachineSkeleton, placeMachine } from "./Skeleton";
import { INCIDENT_KEY, holderLine, useIncidentTasks } from "./tasks";
import {
  blindSpot,
  commitStrip,
  currentState,
  findPostgateMachine,
  proofQuality,
  stateKey,
  stateLabel,
  type PostgateData,
} from "./model";

const REFRESH_MS = 15_000;

export function MasterDiagram({ projectId }: { projectId: string }) {
  const states = useProjectStates(projectId);
  const rules = useProjectRules(projectId);
  const tasks = useIncidentTasks(projectId);
  const ops = useOpsLive();

  const refresh = useRef(() => {});
  refresh.current = () => {
    void rules.refetch();
    void tasks.refetch();
  };
  useEffect(() => {
    const timer = setInterval(() => refresh.current(), REFRESH_MS);
    const off = ops.store.onTransition((row) => {
      if (row.entity_kind === "postgate") refresh.current();
    });
    return () => {
      clearInterval(timer);
      off();
    };
  }, [ops.store]);

  const machine = findPostgateMachine(states.data?.machines);
  const placed = useMemo(() => (machine ? placeMachine(machine) : null), [machine]);
  const pg: PostgateData | null = rules.data?.postgate ?? null;
  const current = pg ? currentState(pg) : null;
  const unknownState = current !== null && placed !== null && !placed.nodes.has(stateKey(current));
  const blind = pg ? blindSpot(pg) : null;
  const commits = pg ? commitStrip(pg) : [];
  const proof = pg ? proofQuality(pg) : null;
  const incidents = (tasks.data?.tasks ?? []).filter((task) => task.key === INCIDENT_KEY);

  return (
    <section className="ui-panel" aria-label="Master">
      <div className="ui-panel-head">
        <h3 className="ui-panel-title">Master</h3>
        <StaleBadge
          stale={unknownState || isSkeletonStale(ops.snapshot)}
          title={
            unknownState
              ? `the daemon is in "${current}", which the drawn machine does not have`
              : "skeleton out of date"
          }
        />
      </div>
      <div className="ui-panel-body">
        <p data-master-state={current ?? "unknown"}>
          {current !== null ? (
            <strong>{current}</strong>
          ) : rules.data === undefined && !rules.isError ? (
            "Reading…"
          ) : (
            <Tip tip={rules.data?.postgate_error ?? "The daemon reported no post-merge gate state."}>
              <span>state unknown</span>
            </Tip>
          )}
          {blind !== null ? (
            <Tip tip={`The daemon does not say whether the tip is ${blind}, so this may be ${blind}.`}>
              <span data-blind={blind}> ?</span>
            </Tip>
          ) : null}
        </p>
        {placed !== null ? (
          <div className="ws-map-ground">
            <DvRoot>
              <MachineSkeleton placed={placed} current={current} store={ops.store} />
            </DvRoot>
          </div>
        ) : states.data !== undefined || states.isError ? (
          <p
            className="ws-map-quiet"
            title="The skeleton is extracted from the code: it needs a `PostgateState` enum whose variants declare their edges."
          >
            No post-merge state machine in the code
          </p>
        ) : null}
        {commits.length > 0 ? (
          <div className="ws-map-ground">
            <DvRoot>
              <CommitStrip commits={commits} />
            </DvRoot>
          </div>
        ) : null}
        {proof !== null ? (
          <p data-proof={proof.kind}>
            <Tip tip="How the culprit was found. A revert can follow from elimination alone.">
              <span>{proof.text}</span>
            </Tip>
          </p>
        ) : null}
        {incidents.map((task) => (
          <p key={task.id} data-incident={task.id}>
            <Tip tip={`${task.title}${task.holder_worktree ? ` · ${task.holder_worktree}` : ""}`}>
              <span>
                #{task.id} {stateLabel(task.status)} · {holderLine(task)}
              </span>
            </Tip>
          </p>
        ))}
      </div>
    </section>
  );
}
