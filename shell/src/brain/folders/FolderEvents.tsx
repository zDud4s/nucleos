import { useState } from "react";
import { useFolderEvents } from "../../data/brain-folders";
import { Disclosure, ErrorNote, Quiet } from "../../ui";

/** What agents (and the theme sweep) did in this folder, read only once the Disclosure opens. */
export function FolderEvents({ id, name }: { id: number; name: string }) {
  const [open, setOpen] = useState(false);
  const events = useFolderEvents(id, open);
  const rows = (events.data ?? []).filter((e) => e.who !== "owner");
  return (
    <Disclosure label={`What agents touched in ${name}`} open={open} onOpenChange={setOpen}>
      {events.isError && <ErrorNote onRetry={() => void events.refetch()}>Could not read this folder's events</ErrorNote>}
      {events.isSuccess && rows.length === 0 && <Quiet says="Nothing yet">No agent has touched this folder.</Quiet>}
      {rows.length > 0 && (
        <ul className="folders-events" aria-label={`Events in ${name}`}>
          {rows.map((e) => (
            <li key={e.id}>
              <b>{e.who}</b> <span>{e.event}</span>
              {e.item_kind !== null && e.item_id !== null && (
                <span>
                  {" "}
                  {e.item_kind} {e.item_id}
                </span>
              )}
              {e.detail !== null && <span> {e.detail}</span>} <time dateTime={e.at}>{e.at}</time>
            </li>
          ))}
        </ul>
      )}
    </Disclosure>
  );
}
