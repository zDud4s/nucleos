// §spec diagramas-vivos §7 piece B: the operation room's root. Hand-made SVG: a circle per stage, the
// count inside it and its size following the count, links thicker the more flowed through them, and the
// Machine circle apart under a hairline. Every circle opens by click, Enter or zooming into it.
import { FUTURE_DASH, hueFor, opacityForAge } from "../common/encoding";
import { Glyph, LinkPath, OuterArc, Waves } from "../common/encoding.tsx";
import { DvRoot } from "../common/Pause";
import { formatAge } from "../journey/model";
import { MACHINE_Y, STAGE_DX, type RootModel, type RootNode } from "./model";
import "./root.css";

/** What a circle opens, as the value of its `data-open-layer`. */
export type RootTarget = "trees" | "machine" | `stage:${string}`;

export const targetOf = (id: RootNode["id"]): RootTarget => (id === "build" ? "trees" : id === "machine" ? "machine" : `stage:${id}`);

function titleOf(n: RootNode): string {
  const parts = [`${n.label}: ${n.observed || n.count > 0 ? `${n.count} items` : "never observed"}`];
  if (n.waiting > 0) parts.push(`${n.waiting} waiting on you`);
  if (n.red > 0) parts.push(`${n.red} red`);
  if (n.stuck > 0) parts.push(`${n.stuck} stuck`);
  if (n.stale > 0) parts.push(`${n.stale} marked stale by the daemon`);
  if (n.oldestAgeS !== null) parts.push(`oldest ${formatAge(n.oldestAgeS)}`);
  return parts.join(" · ");
}

function Circle({ node, verdict, onOpen }: { node: RootNode; verdict: RootModel["verdict"]; onOpen: (target: RootTarget) => void }) {
  const { x, y, r } = node;
  const target = targetOf(node.id);
  const never = !node.observed && node.count === 0;
  const hue = hueFor(node.state);
  const open = () => onOpen(target);
  const master = node.id === "master";
  return (
    <g
      data-node={node.id}
      data-state={node.state}
      data-stale={node.stale > 0 ? node.stale : undefined}
      data-open-layer={target}
      role="button"
      tabIndex={0}
      aria-label={node.label}
      className="root-node"
      opacity={node.oldestAgeS === null ? 1 : opacityForAge(node.oldestAgeS * 1000, { state: node.state })}
      onClick={open}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          open();
        }
      }}
    >
      <title>{titleOf(node)}</title>
      {node.waiting > 0 ? <Waves cx={x} cy={y} r={r} /> : null}
      {/* A daemon mark adds an outer ring on top of the stuck colour. */}
      {node.stale > 0 ? <circle cx={x} cy={y} r={r + 5} className="root-circle" stroke={hue} strokeWidth={1.5} data-ring="stale" /> : null}
      <circle cx={x} cy={y} r={r} className="root-circle" stroke={hue} strokeWidth={2} strokeDasharray={never ? FUTURE_DASH : undefined} />
      {node.state === "running" ? <OuterArc cx={x} cy={y} r={r + 6} state="running" kind="track" working="segment" fraction={1} /> : null}
      {master && verdict !== "unknown" ? (
        <Glyph x={x} y={y} kind={verdict === "red" ? "failed" : "done"} size={20} />
      ) : never ? (
        <Glyph x={x} y={y} kind="question" />
      ) : master ? null : (
        <text x={x} y={y} textAnchor="middle" dominantBaseline="central" fontSize={Math.min(20, 10 + r / 3)} fill="currentColor" data-count={node.count}>
          {node.count}
        </text>
      )}
      <text x={x} y={y + r + 18} textAnchor="middle" fontSize={12} className="root-label">
        {node.label}
      </text>
    </g>
  );
}

export function RootScene({ model, onOpen }: { model: RootModel; onOpen: (target: RootTarget) => void }) {
  const left = -90;
  const right = (model.nodes.length - 1) * STAGE_DX + 90;
  const rule = (MACHINE_Y - 80) / 1.5;
  return (
    <DvRoot className="root-scene">
      <svg
        role="group"
        aria-label="System"
        viewBox={`${left} -80 ${right - left} ${MACHINE_Y + 160}`}
        className="root-svg"
        data-verdict={model.verdict}
      >
        <g data-layer="links">
          {model.links.map((link) => {
            const a = model.nodes.find((n) => n.id === link.from) as RootNode;
            const b = model.nodes.find((n) => n.id === link.to) as RootNode;
            return (
              <g key={`${link.from}-${link.to}`} data-flow={link.flow}>
                <title>{`${link.flow} moved`}</title>
                <LinkPath from={{ x: a.x + a.r + 8, y: a.y }} to={{ x: b.x - b.r - 8, y: b.y }} blocked={link.blocked} width={link.width} linkKey={`${link.from}-${link.to}`} />
              </g>
            );
          })}
        </g>
        {/* Shared resources: apart, a hairline between, no link into the flow. */}
        <line x1={left + 20} x2={right - 20} y1={rule} y2={rule} className="root-rule" />
        {model.nodes.map((n) => (
          <Circle key={n.id} node={n} verdict={model.verdict} onOpen={onOpen} />
        ))}
        <Circle node={model.machine} verdict={model.verdict} onOpen={onOpen} />
      </svg>
    </DvRoot>
  );
}
