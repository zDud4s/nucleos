/**
 * The blocking graph itself: x is order (item, what it holds, what queues behind), y is parallel.
 * Size is one magnitude, how much an item unblocks. Text is labels; values are on hover.
 */
import { LinkPath, Waves, hueFor, SELECTION_CYAN } from "../../diagrams/common";
import { Tip } from "../../ui";
import { place, type BlockingRow } from "./blockingModel";

const COL_W = 200;
const LANE_H = 68;
const NODE_W = 168;
const CX = NODE_W / 2;
const CY = 18;

export const radiusFor = (unblocks: number): number => 7 + 2 * Math.min(unblocks, 4);

type DotData = {
  label: string;
  tip: string;
  radius: number;
  /** Set on waiting items only: they ask for the owner (waves) and can be picked. */
  item?: { selected: boolean; unblocks: number; onSelect: () => void };
};

function Dot({ label, tip, radius, item }: DotData) {
  const drawing = (
    <>
      <svg width={NODE_W} height={CY * 2} aria-hidden="true" overflow="visible">
        {item && <Waves cx={CX} cy={CY} r={radius} />}
        <circle cx={CX} cy={CY} r={radius} fill={hueFor(item ? "waiting" : "neutral")} />
        {item?.selected && <circle data-selected="true" cx={CX} cy={CY} r={radius + 4} fill="none" stroke={SELECTION_CYAN} strokeWidth={1.5} />}
      </svg>
      <span className="blocking-label">{label}</span>
    </>
  );
  return (
    <Tip tip={tip}>
      {({ tipId }) =>
        item ? (
          <button type="button" className="blocking-dot" aria-pressed={item.selected} aria-describedby={tipId} onClick={item.onSelect}>
            {drawing}
          </button>
        ) : (
          <span className="blocking-dot" tabIndex={0} aria-describedby={tipId}>
            {drawing}
          </span>
        )
      }
    </Tip>
  );
}

export function BlockingGraph({ rows, selected, onSelect }: { rows: BlockingRow[]; selected: string; onSelect: (key: string) => void }) {
  const { nodes: placed, lanes, cols } = place(rows);
  const at = new Map(placed.map((p) => [p.id, p]));

  const nodes: (DotData & { id: string })[] = [];
  const edges: { id: string; source: string; target: string; blocked: boolean }[] = [];
  for (const row of rows) {
    const unblocks = row.blocked.length;
    nodes.push({
      id: row.key,
      label: row.item.title,
      tip: `${row.item.title} · waiting since ${row.item.since} · unblocks ${unblocks}`,
      radius: radiusFor(unblocks),
      item: { selected: row.key === selected, unblocks, onSelect: () => onSelect(row.key) },
    });
    for (const b of row.blocked) {
      nodes.push({ id: b.id, label: b.label, tip: b.tip, radius: 7 });
      // Red where the item itself holds it; queuing behind another tree is a neutral dependency.
      edges.push({ id: b.id, source: b.parent ?? row.key, target: b.id, blocked: b.kind !== "after" });
    }
  }
  const radiusOf = new Map(nodes.map((node) => [node.id, node.radius]));
  /** A link leaves and enters at the rim of its circles. */
  const port = (id: string, side: 1 | -1) => {
    const { col, lane } = at.get(id)!;
    return { x: col * COL_W + CX + side * radiusOf.get(id)!, y: lane * LANE_H + CY };
  };

  return (
    <div className="blocking-scroll">
      <div data-testid="blocking-graph" style={{ position: "relative", width: cols * COL_W, height: lanes * LANE_H }}>
        <svg width={cols * COL_W} height={lanes * LANE_H} aria-hidden="true">
          {edges.map((e) => (
            <LinkPath key={e.id} from={port(e.source, 1)} to={port(e.target, -1)} blocked={e.blocked} linkKey={e.id} />
          ))}
        </svg>
        {nodes.map(({ id, ...data }) => (
          <div key={id} className="blocking-node" style={{ left: at.get(id)!.col * COL_W, top: at.get(id)!.lane * LANE_H }}>
            <Dot {...data} />
          </div>
        ))}
      </div>
    </div>
  );
}
