import type { RefObject } from "react";
import { Ban, ChevronDown, CircleHelp, CircleX, FolderTree, GitMerge, LogIn, Mail, Upload, Users, type LucideIcon } from "lucide-react";
import { Button, RelativeTime } from "../../ui";
import { approvalChoices, proposedChoices } from "../../data/waiting-actions";
import type { WaitingItem, WaitingItemType } from "../../data/waiting-items";
import type { InboxGroup } from "./grouping";

const ICON: Partial<Record<WaitingItemType, LucideIcon>> = {
  gate_red: CircleX,
  paths: FolderTree,
  push: Upload,
  question: CircleHelp,
  email: Mail,
  login: LogIn,
  merge: GitMerge,
  contacts: Users,
  exclusion: Ban,
};

/** Type colour, sparingly: a failed gate is danger, approvals take the accent, decisions are info. */
function toneOf(item: WaitingItem): "danger" | "accent" | "info" | "neutral" {
  if (item.type === "gate_red") return "danger";
  if (item.category === "approvals") return "accent";
  if (item.category === "decisions") return "info";
  return "neutral";
}

function Tile({ item }: { item: WaitingItem }) {
  const Icon = ICON[item.type] ?? CircleHelp;
  return (
    <span className="wp-tile" data-tone={toneOf(item)}>
      <Icon size={16} strokeWidth={1.75} aria-hidden="true" />
    </span>
  );
}

export interface InboxListProps {
  groups: InboxGroup[];
  /** Is this group collapsed? */
  shut: (key: string) => boolean;
  selectedId: string | undefined;
  onSelect: (id: string) => void;
  onToggle: (key: string) => void;
  onAccept: (rows: WaitingItem[]) => void;
  /** Approve every plain action approval of the group. */
  onApprove: (rows: WaitingItem[]) => void;
  listRef?: RefObject<HTMLDivElement | null>;
  now?: number;
}

/** The grouped list. Group headers are the only collapsible element of the page. */
export function InboxList({ groups, shut, selectedId, onSelect, onToggle, onAccept, onApprove, listRef, now }: InboxListProps) {
  return (
    <div className="wp-list" ref={listRef} role="group" aria-label="Waiting items" title="J back, K next">
      {groups.map((group) => {
        const closed = shut(group.key);
        const proposals = proposedChoices(group.rows);
        const approvals = approvalChoices(group.rows);
        return (
          <section className="wp-group" key={group.key} data-group={group.key}>
            <div className="wp-grp">
              <h2 className="wp-grp-h">
                <button type="button" className="wp-grp-toggle" aria-expanded={!closed} onClick={() => onToggle(group.key)}>
                  <ChevronDown className="wp-chev" size={14} aria-hidden="true" />
                  <span className="wp-grp-name">{group.label}</span>
                  <span className="wp-grp-count">{group.rows.length}</span>
                </button>
              </h2>
              {!closed && (proposals.length >= 2 || approvals.length >= 2) && (
                <span className="wp-grp-act">
                  {approvals.length >= 2 && (
                    <Button variant="quiet" title={`Approve ${approvals.length} actions`} onClick={() => onApprove(group.rows)}>
                      Approve {approvals.length}
                    </Button>
                  )}
                  {proposals.length >= 2 && (
                    <Button variant="quiet" title={`Accept ${proposals.length} proposals`} onClick={() => onAccept(group.rows)}>
                      Accept {proposals.length}
                    </Button>
                  )}
                </span>
              )}
            </div>
            {!closed &&
              group.rows.map((item) => {
                const current = item.id === selectedId;
                return (
                  <button
                    type="button"
                    key={item.id}
                    className="wp-row"
                    data-id={item.id}
                    aria-current={current}
                    tabIndex={current ? 0 : -1}
                    onClick={() => onSelect(item.id)}
                  >
                    <Tile item={item} />
                    <span className="wp-row-title">
                      <span className="wp-sr">{item.type_label}: </span>
                      {item.title}
                    </span>
                    <span className="wp-age">
                      <RelativeTime at={item.created_at} now={now} bare />
                    </span>
                    {item.summary.trim() !== item.title.trim() && <span className="wp-row-sum">{item.summary}</span>}
                  </button>
                );
              })}
          </section>
        );
      })}
    </div>
  );
}
