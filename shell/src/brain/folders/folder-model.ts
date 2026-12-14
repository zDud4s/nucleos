import type { FolderNode, FolderSuggestion, ItemKind, TreeItem } from "../../data/brain-folders";

/** The folders directly under `parentId`, by name. */
export function childFolders(folders: FolderNode[], parentId: number): FolderNode[] {
  return folders
    .filter((f) => f.parent_id === parentId && f.kind !== "inbox")
    .sort((a, b) => a.name.localeCompare(b.name));
}

/** `id` and every folder below it: where a folder may not be moved into. */
export function selfAndBelow(folders: FolderNode[], id: number): Set<number> {
  const out = new Set<number>([id]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const f of folders) {
      if (f.parent_id !== null && out.has(f.parent_id) && !out.has(f.id)) {
        out.add(f.id);
        grew = true;
      }
    }
  }
  return out;
}

/** A note counts while active; a lesson while active or waiting for approval. */
export function isLive(item: TreeItem): boolean {
  return item.kind === "note" ? item.status === "active" : item.status === "active" || item.status === "proposed";
}

export function itemsIn(items: TreeItem[], folderId: number): TreeItem[] {
  return items.filter((i) => i.folder_id === folderId && isLive(i));
}

export const suggestionKey = (kind: ItemKind, id: number) => `${kind}:${id}`;

export function suggestionsByItem(list: FolderSuggestion[] | undefined): Map<string, FolderSuggestion> {
  const out = new Map<string, FolderSuggestion>();
  for (const s of list ?? []) out.set(suggestionKey(s.item_kind, s.item_id), s);
  return out;
}

/** The folder a picker or a chip names: the root reads as "All", the rest by their path. */
export function folderName(folder: FolderNode | undefined): string {
  if (folder === undefined) return "";
  return folder.kind === "root" ? "All" : folder.path || folder.name;
}

/** The drag payload's type. */
export const DRAG_TYPE = "application/x-brain-folders";

export type Dragged = { type: "item"; kind: ItemKind; id: number } | { type: "folder"; id: number };
