import { useEffect, useId, useRef, useState } from "react";
import { fileName, parentPath } from "../../data/files";
import { Button } from "../../ui";
import { onEscape, type Undo } from "./shared";

/*
 * Why this file does not use the shared `useUndoable`: that hook DELAYS the real action and
 * hides the item meanwhile. A file delete here is already reversible on the server (it goes to
 * the trash and `Restore` brings it back), and a move is undone by moving back, so both run
 * at once and the undo stays valid for as long as it is useful (and answers Ctrl+Z). Only the
 * overlay that announces it times out; the undo itself does not expire.
 */

/* -------------------------------------------------------------- delete -- */

/**
 * A folder that is not empty, said before it goes.
 *
 * The pending tone and not the danger one — nothing has gone wrong, and since
 * the trash nothing here is final either. The folders are named, because with
 * the selection bar stepped aside nothing else on screen says which ones they
 * are, and the note says where their contents go. One click: this used to arm
 * a second "Really delete" button, which was three steps for something the
 * undo beside it takes back in one — the named note is the pause, and the
 * trash is the safety. It takes focus when it opens — on Leave, the answer that
 * keeps everything — because it is the next thing to decide.
 */
export function NotEmptyNote({
  paths,
  busy,
  onConfirm,
  onCancel,
}: {
  paths: string[];
  busy: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const headingId = useId();
  const noteRef = useRef<HTMLDivElement>(null);
  // On the answer that keeps everything: the group's name is still read on the
  // way in, and an Enter pressed on arrival no longer deletes a whole folder.
  useEffect(() => {
    noteRef.current?.querySelector<HTMLElement>("[data-safe]")?.focus();
  }, []);
  const one = paths.length === 1;

  return (
    <div
      ref={noteRef}
      className="fi-ask"
      role="group"
      aria-labelledby={headingId}
      onKeyDown={onEscape(onCancel)}
    >
      <p id={headingId}>{one ? "This folder still has things inside:" : "These folders still have things inside:"}</p>
      <ul className="fi-ask-list">
        {paths.map((target) => (
          <li key={target}>{fileName(target)}/</li>
        ))}
      </ul>
      <p className="fi-ask-then">
        Deleting {one ? "it" : "them"} deletes everything inside too.
      </p>
      <div className="fi-ask-actions">
        <Button variant="ghost" data-safe onClick={onCancel}>
          Keep {one ? "it" : "them"}
        </Button>
        <Button variant="danger" disabled={busy} onClick={onConfirm}>
          Delete with everything inside
        </Button>
      </div>
    </div>
  );
}

/** A path as the page writes a destination: from the root, with a trailing slash. */
function folderLabel(folder: string): string {
  return folder === "" ? "files/" : `files/${folder}/`;
}

/** The undo's sentence as plain words, for the button that stands in for the note. */
export function undoSummary(undo: Undo): string {
  if (undo.kind === "trash") {
    const [first] = undo.items;
    return undo.items.length === 1 && first !== undefined
      ? `deleted ${fileName(first.path)}${first.is_dir ? "/" : ""}`
      : `deleted ${String(undo.items.length)} items`;
  }
  const [first] = undo.moves;
  if (first === undefined) return "";
  if (undo.renamed) return `renamed ${fileName(first.from)} to ${fileName(first.to)}`;
  const into = folderLabel(parentPath(first.to));
  return undo.moves.length === 1
    ? `moved ${fileName(first.from)}${first.is_dir ? "/" : ""} to ${into}`
    : `moved ${String(undo.moves.length)} items to ${into}`;
}

/** How long the undo overlay stays up, in milliseconds. */
export const UNDO_NOTE_MS = 8000;

/**
 * What a delete, a move or a rename just did, and the way back from it.
 *
 * Only the sentence is live; the buttons sit outside the region so a screen
 * reader hears what happened once rather than the controls read along with it.
 */
export function UndoNote({
  undo,
  busy,
  onUndo,
  onDismiss,
}: {
  undo: Undo;
  busy: boolean;
  onUndo: () => void;
  onDismiss: () => void;
}) {
  // The overlay leaves by itself; the undo stays available (Ctrl+Z, the selection bar).
  const [expired, setExpired] = useState(false);
  useEffect(() => {
    setExpired(false);
    const timer = setTimeout(() => setExpired(true), UNDO_NOTE_MS);
    return () => clearTimeout(timer);
  }, [undo]);
  const trashed = undo.kind === "trash" ? undo.items : [];
  const [first] = trashed;
  const [moved] = undo.kind === "move" ? undo.moves : [];
  if (expired) return null;
  return (
    <div className="fi-undo" role="group" aria-label={`Undo: ${undoSummary(undo)}`}>
      <p role="status">
        {undo.kind === "move" && moved !== undefined ? (
          undo.renamed ? (
            <>
              renamed <span className="fi-undo-name">{fileName(moved.from)}</span> to{" "}
              <span className="fi-undo-name">{fileName(moved.to)}</span>
            </>
          ) : undo.moves.length === 1 ? (
            <>
              moved <span className="fi-undo-name">{fileName(moved.from)}{moved.is_dir ? "/" : ""}</span> to{" "}
              <span className="fi-undo-name">{folderLabel(parentPath(moved.to))}</span>
            </>
          ) : (
            <>
              moved {undo.moves.length} items to{" "}
              <span className="fi-undo-name">{folderLabel(parentPath(moved.to))}</span>
            </>
          )
        ) : trashed.length === 1 && first !== undefined ? (
          <>
            deleted <span className="fi-undo-name">{fileName(first.path)}{first.is_dir ? "/" : ""}</span>
          </>
        ) : (
          <>deleted {trashed.length} items</>
        )}
      </p>
      <Button variant="ghost" disabled={busy} aria-keyshortcuts="Control+Z" onClick={onUndo}>
        Undo <UndoKeys />
      </Button>
      <Button variant="quiet" onClick={onDismiss}>
        Dismiss
      </Button>
    </div>
  );
}

/** The undo's verb, for a button with room for one word after "Undo". */
export function undoVerb(undo: Undo): string {
  if (undo.kind === "trash") return "delete";
  return undo.renamed ? "rename" : "move";
}

/**
 * Ctrl+Z, written on the button it stands for. The hint that named it retires
 * after the first open, and nothing else on screen said the key existed.
 * Hidden from the name: `aria-keyshortcuts` on the button says it properly.
 */
export function UndoKeys() {
  return (
    <kbd className="fi-undo-keys" aria-hidden="true">
      Ctrl+Z
    </kbd>
  );
}
