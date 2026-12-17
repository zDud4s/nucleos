import { useEffect, useState, type ReactNode } from "react";
import { Button, type ButtonVariant } from "../../ui";
import type { WaitingChoice, WaitingItem } from "../../data/waiting-items";
import "./waiting-actions.css";

export interface ActionBarProps {
  item: WaitingItem;
  /** Choose `item.choices[index]` (A is 0, D is 1). */
  onChoose: (index: number) => void;
  onAnswer: () => void;
  /** Open the page that edits the item before it is decided; only a `recruit:` item has one. */
  onEdit?: () => void;
  onSkip: () => void;
}

/** The proposal is THE action, the one filled button; with no proposal the first affirming choice keeps the approve green. */
function isProposed(item: WaitingItem, choice: WaitingChoice): boolean {
  return item.proposal?.choice_id === choice.id;
}

function variantOf(item: WaitingItem, choice: WaitingChoice, index: number): ButtonVariant {
  if (item.proposal !== undefined) return isProposed(item, choice) ? "primary" : "ghost";
  return index === 0 && choice.tone === "affirm" ? "approve" : "ghost";
}

/**
 * The one fixed place for the choices: three slots and Skip, the same spot for every item whatever
 * the evidence's length. A slot with nothing in it is an invisible placeholder of the same size, so
 * a button never moves. The width and height come from `--wp-slot` in CSS, never from the label:
 * a long label ellipsizes and says itself in `title`. Between the slots and Skip one muted line says
 * what the hovered or focused button does.
 */
export function ActionBar({ item, onChoose, onAnswer, onEdit, onSkip }: ActionBarProps): ReactNode {
  const [tip, setTip] = useState<string | null>(null);
  useEffect(() => setTip(null), [item.id]);
  const dId = (k: string) => `wp-do-${item.id}-${k}`;
  const hover = (text: string) => ({
    onMouseEnter: () => setTip(text),
    onMouseLeave: () => setTip(null),
    onFocus: () => setTip(text),
    onBlur: () => setTip(null),
  });
  const keys: (string | undefined)[] = ["A", "D"];
  /** A third choice takes the slot Answer would, so only an item that takes no reply can have one. */
  const third = item.answerable ? undefined : item.choices[2];
  const slot = (n: number, choice: WaitingChoice) => {
    const key = keys[n];
    const proposed = isProposed(item, choice);
    return (
      <span key={n} className="wp-slot" {...hover(choice.consequence)}>
        <Button
          variant={variantOf(item, choice, n)}
          onClick={() => onChoose(n)}
          aria-describedby={dId(String(n))}
          aria-keyshortcuts={key}
          title={key === undefined ? choice.label : `${choice.label} (${key})`}
        >
          <span className="wp-slot-label">{choice.label}</span>
        </Button>
        {proposed && (
          <span className="wp-prop" aria-hidden="true">
            Proposed
          </span>
        )}
      </span>
    );
  };

  return (
    <div className="wp-actions" data-testid="wp-actions">
      <div className="wp-actions-in">
        <div className="wp-choices" role="group" aria-label="Your options">
          {[0, 1].map((n) => {
            const choice = item.choices[n];
            if (choice === undefined) return <span key={n} className="wp-slot" aria-hidden="true" data-empty="" />;
            return slot(n, choice);
          })}
          {item.answerable ? (
            <span className="wp-slot" {...hover(item.answer_consequence ?? "")}>
              <Button onClick={onAnswer} aria-describedby={dId("answer")} aria-keyshortcuts="R" title="Answer (R)">
                <span className="wp-slot-label">Answer&hellip;</span>
              </Button>
            </span>
          ) : onEdit !== undefined && item.id.startsWith("recruit:") ? (
            <span className="wp-slot" {...hover("Change the recruit's fields before hiring.")}>
              <Button onClick={onEdit} title="Edit">
                <span className="wp-slot-label">Edit&hellip;</span>
              </Button>
            </span>
          ) : third !== undefined ? (
            slot(2, third)
          ) : (
            <span className="wp-slot" aria-hidden="true" data-empty="" />
          )}
        </div>
        <p className="wp-hint">{tip}</p>
        {item.choices.map((c, n) => (
          <span key={c.id} className="wp-sr" id={dId(String(n))}>
            {c.consequence}
          </span>
        ))}
        {item.answerable && (
          <span className="wp-sr" id={dId("answer")}>
            {item.answer_consequence ?? ""}
          </span>
        )}
        <Button variant="quiet" onClick={onSkip} title="Skip (S)" aria-keyshortcuts="S">
          Skip
        </Button>
      </div>
    </div>
  );
}
