// §spec atlas-sequence
import { DAEMON_NAME } from "../copy";
import { useId } from "react";
import { layoutSequence, useMapFlows, type FlowCheck } from "../data/map-flows";
import { absolutePath } from "../data/project-code";
import { editorAvailable, openInVscode, vscodeUrl } from "../lib/vscode";
import { ErrorNote, Skeleton } from "../ui";

const DANGER = "var(--tone-danger-fg)";
const COLUMN = 170;
const NO_FLOWS = "No flows declared. Add them to .nucleos/flows.yaml.";
const HOW_TO_DECLARE =
  "Declare them as " +
  `flows: [{ name, steps: [{ participant, path, fn }] }], and the ${DAEMON_NAME} verifies each step ` +
  "against the code.";

/**
 * Every declared flow of the project as a sequence diagram: one lifeline per participant, one
 * arrow per call labelled with the fn. The núcleo verified each step against the code, so a
 * flow that drifted says which step broke instead of drawing a diagram that lies.
 */
export function SequenceView({ projectId }: { projectId: string }) {
  const flows = useMapFlows(projectId);
  if (flows.isError) {
    return <ErrorNote>The {DAEMON_NAME} could not read the declared flows of this project.</ErrorNote>;
  }
  if (flows.data === undefined) {
    return <Skeleton label="Reading the declared flows" variant="lines" lines={3} />;
  }
  const { data } = flows;
  if (data.error !== null) {
    return <ErrorNote>{`${data.file} could not be read: ${data.error}`}</ErrorNote>;
  }
  if (!data.declared || data.flows.length === 0) {
    return (
      <p className="ws-map-quiet" title={HOW_TO_DECLARE}>
        {NO_FLOWS}
      </p>
    );
  }
  return (
    <div className="ws-map-stack">
      {data.flows.map((flow) => (
        <FlowSection key={flow.name} flow={flow} root={data.root} />
      ))}
    </div>
  );
}

function FlowSection({ flow, root }: { flow: FlowCheck; root: string }) {
  const marker = useId();
  const { participants, arrows } = layoutSequence(flow);
  const x = (index: number) => 90 + COLUMN * index;
  const height = 60 + 34 * arrows.length;
  const width = 90 + COLUMN * Math.max(participants.length - 1, 0) + 120;
  const broken = flow.broken_step === null ? undefined : flow.steps[flow.broken_step];

  return (
    <section aria-label={`Flow ${flow.name}`} className="ui-panel ws-map-flow">
      <div className="ui-panel-head">
        <h3 className="ui-panel-title">{flow.name}</h3>
        <div className="ui-panel-aside">
          <span className="ws-figure">{flow.steps.length}</span>
          <span className="ws-dot" data-tone={flow.stale ? "danger" : "active"} aria-hidden="true" />
        </div>
      </div>
      <div className="ui-panel-body">
      {flow.stale && broken !== undefined && flow.broken_step !== null ? (
        <p className="ws-map-flow-status" data-stale="">
          {`Stale: step ${flow.broken_step + 1} (${broken.fn}) broke: ${broken.reason ?? "unknown"}`}
        </p>
      ) : flow.stale ? (
        <p className="ws-map-flow-status" data-stale="">
          Stale: the flow no longer matches the code.
        </p>
      ) : (
        <p className="ws-map-flow-status">Verified against the code</p>
      )}
      <div className="ws-map-ground">
      <svg
        role="img"
        aria-label={`Sequence of ${flow.name}`}
        width={width}
        height={height}
        viewBox={`0 0 ${width} ${height}`}
        style={{ maxWidth: "100%", overflow: "visible" }}
      >
        <defs>
          <marker
            id={marker}
            viewBox="0 0 10 10"
            refX="9"
            refY="5"
            markerWidth="7"
            markerHeight="7"
            orient="auto-start-reverse"
          >
            <path d="M 0 0 L 10 5 L 0 10 z" fill="context-stroke" />
          </marker>
        </defs>
        {participants.map((participant, i) => (
          <g key={participant}>
            <rect
              x={x(i) - 60}
              y={8}
              width={120}
              height={24}
              rx={4}
              fill="none"
              stroke="currentColor"
              opacity={0.5}
            />
            <text x={x(i)} y={24} textAnchor="middle" fontSize={12} fill="currentColor">
              {participant}
            </text>
            <line
              x1={x(i)}
              y1={32}
              x2={x(i)}
              y2={height}
              stroke="currentColor"
              opacity={0.35}
              strokeDasharray="4 4"
            />
          </g>
        ))}
        {arrows.map((arrow, j) => {
          const y = 70 + 34 * j;
          const step = flow.steps[arrow.step];
          const stroke = arrow.broken ? DANGER : "currentColor";
          const dash = arrow.kind === "async" ? "6 3" : undefined;
          const x1 = x(arrow.from);
          const x2 = x(arrow.to);
          const self = arrow.from === arrow.to;
          return (
            <g key={arrow.step} data-step={arrow.step} opacity={arrow.unchecked ? 0.4 : 1}>
              <title>{`${step.fn} (${step.path}:${step.line ?? "?"})`}</title>
              {self ? (
                <path
                  d={`M ${x1} ${y} h 28 v 12 h -28`}
                  fill="none"
                  stroke={stroke}
                  strokeDasharray={dash}
                  markerEnd={`url(#${marker})`}
                />
              ) : (
                <line
                  x1={x1}
                  y1={y}
                  x2={x2}
                  y2={y}
                  stroke={stroke}
                  strokeDasharray={dash}
                  markerEnd={`url(#${marker})`}
                />
              )}
              <text
                x={self ? x1 + 34 : (x1 + x2) / 2}
                y={y - 6}
                textAnchor={self ? "start" : "middle"}
                fontSize={11}
                fill={stroke}
              >
                {arrow.label}
              </text>
            </g>
          );
        })}
      </svg>
      </div>
      <ol className="ws-list ws-map-steps">
        {flow.steps.map((step, i) => {
          const target = absolutePath(root, step.path);
          // The broken step's reason is already in the stale line above the diagram.
          const showReason = !step.ok && step.reason !== null && i !== flow.broken_step;
          return (
            <li key={i} className="ws-li">
              <span className="ws-li-name">{`${step.participant} · ${step.fn} `}</span>
              {target === null ? null : !editorAvailable() ? (
                // The editor opens on the main machine only, so here it is a location, not a link.
                <span>{step.line === null ? step.path : `${step.path}:${step.line}`}</span>
              ) : (
                <a
                  href={vscodeUrl(target, step.line)}
                  onClick={(event) => {
                    event.preventDefault();
                    void openInVscode(target, step.line);
                  }}
                >
                  {step.line === null ? step.path : `${step.path}:${step.line}`}
                </a>
              )}
              {showReason ? <span style={{ color: DANGER }}>{` (${step.reason})`}</span> : null}
            </li>
          );
        })}
      </ol>
      </div>
    </section>
  );
}
