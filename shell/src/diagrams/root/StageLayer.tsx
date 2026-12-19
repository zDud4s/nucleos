// §spec diagramas-vivos §7 piece B: the layer under a root circle — one circle per item, left to right,
// the ones waiting on the owner kept in view when the row folds into "+k".
import { hueFor, opacityForAge } from "../common/encoding";
import { Glyph, Waves } from "../common/encoding.tsx";
import { DvRoot } from "../common/Pause";
import { EMPTY_MARKS, markKey, reasonText, type StaleMarks } from "../alarms/model";
import type { Token } from "../journey/model";
import { formatAge } from "../journey/model";
import { foldTokens, type RootNode } from "./model";
import "./root.css";

const DX = 110;
const R = 17;

const short = (text: string) => (text.length > 16 ? `${text.slice(0, 15)}…` : text);

export function StageLayer({ node, onSelect, marks = EMPTY_MARKS }: { node: RootNode; onSelect: (token: Token) => void; marks?: StaleMarks }) {
  if (node.tokens.length === 0) {
    return (
      <p className="text-sm text-text-faint" data-testid="stage-empty">
        Nothing in {node.label}.
      </p>
    );
  }
  const { shown, hidden } = foldTokens(node.tokens);
  const width = (shown.length + (hidden > 0 ? 1 : 0)) * DX;
  return (
    <DvRoot className="root-scene">
      <svg role="group" aria-label={node.label} viewBox={`-60 -50 ${width + 20} 110`} className="root-svg" style={{ maxHeight: 240 }}>
        {shown.map((token, i) => {
          const x = i * DX;
          const age = token.ageS === null ? null : formatAge(token.ageS);
          const reason = marks.get(markKey(token.kind, token.id));
          const state = reason !== undefined && token.state !== "waiting" && token.state !== "done" && token.state !== "cancelled" ? "stuck" : token.state;
          return (
            <g
              key={`${token.kind}:${token.id}`}
              data-token={`${token.kind}:${token.id}`}
              data-state={state}
              data-stale={reason}
              role="button"
              tabIndex={0}
              aria-label={token.label}
              className="root-node"
              opacity={token.ageS === null ? 1 : opacityForAge(token.ageS * 1000, { state })}
              onClick={() => onSelect(token)}
              onKeyDown={(event) => {
                if (event.key === "Enter" || event.key === " ") {
                  event.preventDefault();
                  onSelect(token);
                }
              }}
            >
              <title>{[token.label, token.kind, token.cause, reason === undefined ? null : reasonText(reason), age].filter(Boolean).join(" · ")}</title>
              {token.state === "waiting" ? <Waves cx={x} cy={0} r={R} /> : null}
              {reason === undefined ? null : <circle cx={x} cy={0} r={R + 4} className="root-circle" stroke={hueFor(state)} strokeWidth={1.5} data-ring="stale" />}
              <circle cx={x} cy={0} r={R} className="root-circle" stroke={hueFor(state)} strokeWidth={2} />
              {token.state === "red" ? <Glyph x={x} y={0} kind="failed" /> : token.state === "done" ? <Glyph x={x} y={0} kind="done" /> : null}
              <text x={x} y={R + 18} textAnchor="middle" fontSize={11} className="root-label">
                {short(token.label)}
              </text>
            </g>
          );
        })}
        {hidden > 0 ? (
          <g data-fold={hidden}>
            <title>{`${hidden} more`}</title>
            <circle cx={shown.length * DX} cy={0} r={8} className="root-circle" stroke={hueFor("done")} strokeWidth={1} strokeOpacity={0.5} />
            <Glyph x={shown.length * DX} y={0} kind="plus" k={hidden} size={9} />
          </g>
        ) : null}
      </svg>
    </DvRoot>
  );
}
