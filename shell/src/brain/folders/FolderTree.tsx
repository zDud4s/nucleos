import { useState, type DragEvent } from "react";
import { isApiRefusal } from "../../data/client";
import {
  useCreateFolder,
  useDeleteFolder,
  useFolderSuggestions,
  useFolderTree,
  useMoveContents,
  useMoveFolder,
  useMoveItem,
  useRenameFolder,
  useSetVisibility,
  type FolderNode,
  type FolderTree as Tree,
  type TreeItem,
} from "../../data/brain-folders";
import { Button, Disclosure, ErrorNote, Skeleton, StateView, Tip } from "../../ui";
import { Mark } from "../marks";
import { FolderEvents } from "./FolderEvents";
import {
  childFolders,
  DRAG_TYPE,
  itemsIn,
  selfAndBelow,
  suggestionKey,
  suggestionsByItem,
  type Dragged,
} from "./folder-model";
import { MoveTo } from "./MoveTo";
import { SuggestionChip } from "./SuggestionChip";
import "./folders.css";

type Editing = { mode: "rename" | "new"; id: number } | null;

/** The Folders tab: the Inbox on top, then the folders as an expandable tree of notes and lessons. */
export function FolderTree({ onItem }: { onItem?: (ref: string) => void }) {
  const tree = useFolderTree();
  const suggestions = useFolderSuggestions();
  if (tree.isPending) return <Skeleton label="Loading folders" lines={4} />;
  if (tree.isError) {
    return (
      <StateView
        kind="error"
        title="Folders could not be read"
        action={<Button onClick={() => void tree.refetch()}>Retry</Button>}
      />
    );
  }
  return <TreeBody tree={tree.data} suggestions={suggestionsByItem(suggestions.data)} onItem={onItem} />;
}

function TreeBody({
  tree,
  suggestions,
  onItem,
}: {
  tree: Tree;
  suggestions: ReturnType<typeof suggestionsByItem>;
  onItem?: (ref: string) => void;
}) {
  const root = tree.folders.find((f) => f.kind === "root");
  const inbox = tree.folders.find((f) => f.id === tree.inbox_id);
  const [editing, setEditing] = useState<Editing>(null);
  const create = useCreateFolder();
  const moveItem = useMoveItem();
  const moveFolder = useMoveFolder();
  const failure = create.error ?? moveItem.error ?? moveFolder.error;
  const ctx: Ctx = { tree, suggestions, editing, setEditing, onItem };

  function drop(target: FolderNode, event: DragEvent) {
    event.preventDefault();
    const raw = event.dataTransfer.getData(DRAG_TYPE);
    if (raw === "") return;
    let what: Dragged;
    try {
      what = JSON.parse(raw) as Dragged;
    } catch {
      return;
    }
    if (what.type === "item") moveItem.mutate({ kind: what.kind, id: what.id, folderId: target.id });
    else if (!selfAndBelow(tree.folders, what.id).has(target.id)) {
      moveFolder.mutate({ id: what.id, parentId: target.id });
    }
  }
  const ctxWithDrop: Ctx = { ...ctx, drop };

  return (
    <div className="folders">
      <div className="folders-bar">
        <Button
          intent="create"
          disabled={root === undefined}
          onClick={() => root !== undefined && setEditing({ mode: "new", id: root.id })}
        >
          New folder
        </Button>
        <Tip
          name="About folders"
          tip="Folders are for you; agents read the ones that are visible. Drag a note or a folder onto another folder to move it."
        />
      </div>
      {failure !== null && <ErrorNote>{refusalText(failure)}</ErrorNote>}
      {editing?.mode === "new" && editing.id === root?.id && (
        <NameForm
          label="New folder name"
          initial=""
          onCancel={() => setEditing(null)}
          onSave={(name) => create.mutate({ name, parentId: editing.id }, { onSuccess: () => setEditing(null) })}
        />
      )}
      {inbox !== undefined && <InboxSection inbox={inbox} unfiled={tree.unfiled} ctx={ctxWithDrop} />}
      <ul className="folders-list" aria-label="Folders">
        {root !== undefined &&
          childFolders(tree.folders, root.id).map((f) => <FolderBranch key={f.id} folder={f} ctx={ctxWithDrop} depth={1} />)}
      </ul>
    </div>
  );
}

interface Ctx {
  tree: Tree;
  suggestions: ReturnType<typeof suggestionsByItem>;
  editing: Editing;
  setEditing: (next: Editing) => void;
  onItem?: (ref: string) => void;
  drop?: (target: FolderNode, event: DragEvent) => void;
}

function refusalText(error: unknown): string {
  if (isApiRefusal(error)) {
    if (error.code === "cycle") return "A folder cannot go inside itself";
    if (error.code === "too_deep") return "Folders can only go eight levels deep";
    if (error.code === "exists") return "A folder with that name is already there";
    if (error.code === "invalid_name" || error.code === "too_long") return "That name does not work";
    return error.detail || "The change was refused";
  }
  return "The change did not go through";
}

function InboxSection({ inbox, unfiled, ctx }: { inbox: FolderNode; unfiled: number; ctx: Ctx }) {
  const [open, setOpen] = useState(true);
  const items = itemsIn(ctx.tree.items, inbox.id);
  return (
    <section className="folders-inbox" aria-label="Inbox">
      <div
        className="folders-row"
        onDragOver={(e) => e.preventDefault()}
        onDrop={(e) => ctx.drop?.(inbox, e)}
      >
        <button type="button" className="folders-toggle" aria-expanded={open} onClick={() => setOpen(!open)}>
          <span aria-hidden="true">{open ? "▾" : "▸"}</span> Inbox <span className="folders-count">{unfiled}</span>
        </button>
      </div>
      {open && (
        <ul className="folders-items" aria-label="Inbox items">
          {items.map((item) => (
            <ItemRow key={`${item.kind}:${item.id}`} item={item} ctx={ctx} />
          ))}
        </ul>
      )}
    </section>
  );
}

function FolderBranch({ folder, ctx, depth }: { folder: FolderNode; ctx: Ctx; depth: number }) {
  const [open, setOpen] = useState(depth <= 1);
  const rename = useRenameFolder();
  const create = useCreateFolder();
  const move = useMoveFolder();
  const remove = useDeleteFolder();
  const moveContents = useMoveContents();
  const visibility = useSetVisibility();
  const [notEmpty, setNotEmpty] = useState(false);
  const kids = childFolders(ctx.tree.folders, folder.id);
  const items = itemsIn(ctx.tree.items, folder.id);
  const below = selfAndBelow(ctx.tree.folders, folder.id);
  const failure = rename.error ?? create.error ?? move.error ?? visibility.error ?? moveContents.error;
  const editingHere = ctx.editing?.id === folder.id ? ctx.editing.mode : null;
  const targets = ctx.tree.folders;

  function onDelete() {
    remove.mutate(folder.id, {
      onError: (error) => {
        if (isApiRefusal(error) && error.code === "not_empty") setNotEmpty(true);
      },
    });
  }

  return (
    <li className="folders-branch" aria-label={folder.name}>
      <div
        className="folders-row"
        draggable
        onDragStart={(e) => e.dataTransfer.setData(DRAG_TYPE, JSON.stringify({ type: "folder", id: folder.id } satisfies Dragged))}
        onDragOver={(e) => e.preventDefault()}
        onDrop={(e) => ctx.drop?.(folder, e)}
      >
        <button
          type="button"
          className="folders-toggle"
          aria-expanded={open}
          aria-label={`${folder.name}, ${folder.items} ${folder.items === 1 ? "item" : "items"}`}
          onClick={() => setOpen(!open)}
        >
          <span aria-hidden="true">{open ? "▾" : "▸"}</span> {folder.name}{" "}
          <span className="folders-count">{folder.items}</span>
        </button>
        <button
          type="button"
          className={`folders-eye${folder.agent_visible ? " folders-eye-on" : ""}`}
          aria-pressed={folder.agent_visible}
          aria-label={`Agents can see ${folder.name}`}
          title={
            folder.visibility === "inherit"
              ? `${folder.agent_visible ? "Visible" : "Hidden"} (follows the parent)`
              : folder.agent_visible
                ? "Visible to agents"
                : "Hidden from agents"
          }
          disabled={visibility.isPending}
          onClick={() => visibility.mutate({ id: folder.id, visibility: folder.agent_visible ? "off" : "on" })}
        >
          <EyeIcon open={folder.agent_visible} />
        </button>
        <Disclosure label="Actions">
          <span className="folders-actions">
            <Button variant="quiet" onClick={() => ctx.setEditing({ mode: "new", id: folder.id })}>
              New folder
            </Button>
            <Button variant="quiet" onClick={() => ctx.setEditing({ mode: "rename", id: folder.id })}>
              Rename
            </Button>
            <MoveTo
              label={`Move ${folder.name}`}
              folders={targets}
              exclude={below}
              onPick={(parentId) => move.mutate({ id: folder.id, parentId })}
            />
            <Button variant="danger" disabled={remove.isPending} onClick={onDelete}>
              Delete
            </Button>
          </span>
        </Disclosure>
      </div>
      {failure !== null && <ErrorNote>{refusalText(failure)}</ErrorNote>}
      {notEmpty && (
        <div className="folders-notempty" role="group" aria-label={`Delete ${folder.name}`}>
          <MoveTo
            label={`Move contents of ${folder.name}`}
            text="Move contents to..."
            folders={targets}
            exclude={below}
            onPick={(to) =>
              moveContents.mutate({ id: folder.id, to }, { onSuccess: () => remove.mutate(folder.id, { onSuccess: () => setNotEmpty(false) }) })
            }
          />
          <Button variant="quiet" onClick={() => setNotEmpty(false)}>
            Cancel
          </Button>
        </div>
      )}
      {editingHere !== null && (
        <NameForm
          label={editingHere === "rename" ? "New name" : "New folder name"}
          initial={editingHere === "rename" ? folder.name : ""}
          onCancel={() => ctx.setEditing(null)}
          onSave={(name) => {
            const done = { onSuccess: () => ctx.setEditing(null) };
            if (editingHere === "rename") rename.mutate({ id: folder.id, name }, done);
            else create.mutate({ name, parentId: folder.id }, done);
          }}
        />
      )}
      {open && (
        <>
          {folder.has_text && <span className="folders-hastext" title="This folder has a text of its own" />}
          <ul className="folders-list">
            {kids.map((k) => (
              <FolderBranch key={k.id} folder={k} ctx={ctx} depth={depth + 1} />
            ))}
          </ul>
          <ul className="folders-items" aria-label={`Items in ${folder.name}`}>
            {items.map((item) => (
              <ItemRow key={`${item.kind}:${item.id}`} item={item} ctx={ctx} />
            ))}
          </ul>
          <FolderEvents id={folder.id} name={folder.name} />
        </>
      )}
    </li>
  );
}

function ItemRow({ item, ctx }: { item: TreeItem; ctx: Ctx }) {
  const move = useMoveItem();
  // Only an unfiled item is offered a folder: a suggestion can outlive a move until the next weekly run.
  const suggestion =
    item.folder_id === ctx.tree.inbox_id ? ctx.suggestions.get(suggestionKey(item.kind, item.id)) : undefined;
  const ref = item.kind === "note" ? `note:${item.id}` : `knowledge:${item.id}`;
  return (
    <li
      className="folders-item"
      draggable
      onDragStart={(e) =>
        e.dataTransfer.setData(DRAG_TYPE, JSON.stringify({ type: "item", kind: item.kind, id: item.id } satisfies Dragged))
      }
    >
      <Mark hue={item.kind === "note" ? "note" : "k-semantic"} />
      <button type="button" className="folders-item-title" onClick={() => ctx.onItem?.(ref)}>
        {item.title}
      </button>
      {suggestion !== undefined && <SuggestionChip suggestion={suggestion} folders={ctx.tree.folders} title={item.title} />}
      <MoveTo
        label={`Move ${item.title}`}
        folders={ctx.tree.folders}
        exclude={new Set([item.folder_id])}
        onPick={(folderId) => move.mutate({ kind: item.kind, id: item.id, folderId })}
      />
    </li>
  );
}

function NameForm({
  label,
  initial,
  onSave,
  onCancel,
}: {
  label: string;
  initial: string;
  onSave: (name: string) => void;
  onCancel: () => void;
}) {
  const [name, setName] = useState(initial);
  const trimmed = name.trim();
  return (
    <form
      className="folders-form"
      onSubmit={(e) => {
        e.preventDefault();
        if (trimmed !== "") onSave(trimmed);
      }}
    >
      <input className="folders-input" aria-label={label} value={name} autoFocus onChange={(e) => setName(e.target.value)} />
      <Button type="submit" variant="primary" disabled={trimmed === ""}>
        Save
      </Button>
      <Button variant="quiet" onClick={onCancel}>
        Cancel
      </Button>
    </form>
  );
}

function EyeIcon({ open }: { open: boolean }) {
  return (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden="true">
      <path d="M1 8s2.5-4.5 7-4.5S15 8 15 8s-2.5 4.5-7 4.5S1 8 1 8Z" />
      {open ? <circle cx="8" cy="8" r="2" fill="currentColor" /> : <path d="M2 14 14 2" />}
    </svg>
  );
}
