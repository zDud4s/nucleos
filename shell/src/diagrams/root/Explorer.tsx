// §spec diagramas-vivos §7 piece B: the left explorer (folders = root circles, files = their items) and the
// list of what waits on the owner. Both are on every layer, so the room is never only a picture.
import { useState, type ReactNode } from "react";
import { reasonText } from "../alarms/model";
import { hueFor } from "../common/encoding";
import { formatAge, type Token } from "../journey/model";
import type { PendingItem, RootModel, RootNode } from "./model";
import "./root.css";

export interface ExplorerProps {
  model: RootModel;
  /** The circle shown now (`trees` is Build), or null on the system layer. */
  current: string | null;
  onSystem: () => void;
  onOpen: (node: RootNode) => void;
  onSelect: (token: Token, stage: RootNode["id"]) => void;
  onPending: (item: PendingItem) => void;
  /** The action that fixes a stale item, drawn under its row. */
  renderAction?: (item: PendingItem) => ReactNode;
}

function Dot({ state, filled }: { state: Parameters<typeof hueFor>[0]; filled?: boolean }) {
  const hue = hueFor(state);
  return <span aria-hidden="true" className="root-dot" style={{ color: hue, background: filled ? hue : "transparent" }} />;
}

export function Explorer({ model, current, onSystem, onOpen, onSelect, onPending, renderAction }: ExplorerProps) {
  const [open, setOpen] = useState<ReadonlySet<string>>(() => new Set());
  const [listed, setListed] = useState(false);
  const toggle = (id: string) =>
    setOpen((prev) => {
      const next = new Set(prev);
      if (!next.delete(id)) next.add(id);
      return next;
    });
  const folders = [...model.nodes, model.machine];
  return (
    <nav aria-label="Explorer" data-own className="root-explorer">
      <button type="button" className="root-row" aria-current={current === null} onClick={onSystem}>
        <span className="root-name">nucleos</span>
      </button>
      <ul aria-label="Stages" className="flex flex-col gap-px">
        {folders.map((node) => {
          const expanded = open.has(node.id);
          return (
            <li key={node.id}>
              <div className="root-row" aria-current={current === node.id}>
                <button
                  type="button"
                  aria-label={`${expanded ? "Collapse" : "Expand"} ${node.label}`}
                  aria-expanded={expanded}
                  disabled={node.tokens.length === 0}
                  onClick={() => toggle(node.id)}
                >
                  {node.tokens.length === 0 ? "" : expanded ? "▾" : "▸"}
                </button>
                <Dot state={node.state} filled={node.id === "master" && model.verdict === "green"} />
                <button type="button" className="root-name" onClick={() => onOpen(node)}>
                  {node.label}
                </button>
                {node.waiting > 0 ? <span className="root-count">?{node.waiting}</span> : <span className="root-count">{node.count}</span>}
              </div>
              {expanded ? (
                <ul aria-label={`${node.label} items`}>
                  {node.tokens.map((token) => (
                    <li key={`${token.kind}:${token.id}`}>
                      <button type="button" className="root-row" style={{ paddingLeft: 28, width: "100%" }} onClick={() => onSelect(token, node.id)}>
                        <Dot state={token.state} />
                        <span className="root-name">{token.label}</span>
                      </button>
                    </li>
                  ))}
                </ul>
              ) : null}
            </li>
          );
        })}
      </ul>
      <section aria-label="Waiting on you" className="mt-3">
        <button type="button" className="root-row" aria-expanded={listed} onClick={() => setListed((v) => !v)}>
          <Dot state="waiting" />
          <span className="root-name">Waiting on you</span>
          <span className="root-count" data-testid="pending-count">
            {model.pending.length}
          </span>
        </button>
        {listed || model.pending.length > 0 ? (
          <ul aria-label="Pending">
            {model.pending.length === 0 ? (
              <li className="root-count">—</li>
            ) : (
              model.pending.map((item) => (
                <li key={`${item.token.kind}:${item.token.id}`} data-stale={item.stale ?? undefined}>
                  <button type="button" className="root-row" style={{ width: "100%" }} title={item.stale === null ? item.token.label : `${item.token.label} · ${reasonText(item.stale)}`} onClick={() => onPending(item)}>
                    <Dot state={item.stale === null ? "waiting" : "stuck"} />
                    <span className="root-name">{item.token.label}</span>
                    {item.stale === null ? null : <span className="root-count">{reasonText(item.stale)}</span>}
                    <span className="root-count">{item.token.ageS === null ? "" : formatAge(item.token.ageS)}</span>
                  </button>
                  {item.stale !== null && renderAction !== undefined ? renderAction(item) : null}
                </li>
              ))
            )}
          </ul>
        ) : null}
      </section>
    </nav>
  );
}
