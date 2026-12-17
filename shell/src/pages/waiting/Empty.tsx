import type { ReactNode } from "react";
import { Button } from "../../ui";
import type { WaitingHandledItem } from "../../data/useWaitingItems";
import "./waiting-actions.css";

export interface EmptyProps {
  handled: readonly WaitingHandledItem[];
  onReopen: (item: WaitingHandledItem) => void;
}

/** "Handled today": what the person did, as the daemon sends it. Reopen shows only where the daemon allows it. */
function HandledList({ handled, onReopen }: EmptyProps): ReactNode {
  return (
    <div className="wp-handled">
      <h3 className="wp-handled-head">
        Handled today <span>{handled.length}</span>
      </h3>
      <ul className="wp-handled-list">
        {handled.map((h) => (
          <li key={h.id}>
            <span className="wp-handled-verb">{h.past}</span>
            <span className="wp-handled-title" title={h.title}>
              {h.title}
            </span>
            {h.reopenable && (
              <Button variant="link" onClick={() => onReopen(h)}>
                Reopen
              </Button>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

/** Nothing waiting; below it what was handled today. */
export function Empty({ handled, onReopen }: EmptyProps): ReactNode {
  return (
    <div className="wp-empty">
      <p>Nothing waiting</p>
      {handled.length > 0 && <HandledList handled={handled} onReopen={onReopen} />}
    </div>
  );
}
