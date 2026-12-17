import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";

/**
 * The Brain's folders, as hooks — `core/src/http/brain_folders.rs`.
 *
 * | what                  | route                                          |
 * |-----------------------|------------------------------------------------|
 * | the tree              | `GET /brain/folders`                           |
 * | new folder            | `POST /brain/folders`                          |
 * | rename / move folder  | `PATCH /brain/folders/{id}`                    |
 * | delete                | `DELETE /brain/folders/{id}`                   |
 * | move the contents     | `POST /brain/folders/{id}/move-contents`       |
 * | agent visibility      | `PUT /brain/folders/{id}/agent-visible`        |
 * | what agents touched   | `GET /brain/folders/{id}/events`               |
 * | file a note / lesson  | `PATCH /owner-notes/{id}/folder`, `PATCH /knowledge/{id}/folder` |
 * | suggestions           | `GET /brain/folders/suggestions`               |
 * | accept (moves it)     | `POST /brain/folders/suggestions/{kind}/{id}/accept` |
 * | dismiss               | `POST /brain/folders/suggestions/{kind}/{id}/dismiss` |
 */

export type FolderKind = "user" | "inbox" | "root";
export type Visibility = "inherit" | "on" | "off";
export type ItemKind = "note" | "lesson";

export interface FolderNode {
  id: number;
  parent_id: number | null;
  name: string;
  kind: FolderKind;
  path: string;
  visibility: Visibility;
  /** The effective answer after inheritance. */
  agent_visible: boolean;
  has_text: boolean;
  items: number;
  folders: number;
}

export interface TreeItem {
  id: number;
  kind: ItemKind;
  title: string;
  folder_id: number;
  status: string;
}

export interface FolderTree {
  folders: FolderNode[];
  items: TreeItem[];
  unfiled: number;
  inbox_id: number;
}

export interface FolderEvent {
  id: number;
  event: string;
  who: string;
  at: string;
  item_kind: string | null;
  item_id: number | null;
  detail: string | null;
}

/** A folder proposed for an item sitting in the Inbox, or for a lesson waiting for approval. */
export interface FolderSuggestion {
  item_kind: ItemKind;
  item_id: number;
  folder_id: number;
  theme_id: number | null;
  score: number;
  created_at: string;
}

export function useFolderTree(enabled = true) {
  return useQuery({
    queryKey: keys.brainFolders.tree,
    queryFn: () => apiFetch<FolderTree>("/brain/folders"),
    enabled,
  });
}

export function useFolderEvents(id: number, enabled: boolean) {
  return useQuery({
    queryKey: keys.brainFolders.events(id),
    queryFn: () => apiFetch<FolderEvent[]>(`/brain/folders/${id}/events?limit=20`),
    enabled,
  });
}

export function useFolderSuggestions() {
  return useQuery({
    queryKey: keys.brainFolders.suggestions,
    queryFn: () => apiFetch<FolderSuggestion[]>("/brain/folders/suggestions"),
    retry: false,
  });
}

/** Every folder write refreshes the tree and the suggestions. */
function useFolderMutation<V, R = unknown>(run: (v: V) => Promise<R>) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: run,
    retry: false,
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: keys.brainFolders.all });
    },
  });
}

const json = (method: string, body: unknown): RequestInit => ({ method, body: JSON.stringify(body) });

export const useCreateFolder = () =>
  useFolderMutation((v: { name: string; parentId?: number }) =>
    apiFetch<{ id: number }>("/brain/folders", json("POST", { name: v.name, parent_id: v.parentId })),
  );

export const useRenameFolder = () =>
  useFolderMutation((v: { id: number; name: string }) =>
    apiFetch<{ id: number }>(`/brain/folders/${v.id}`, json("PATCH", { name: v.name })),
  );

export const useMoveFolder = () =>
  useFolderMutation((v: { id: number; parentId: number | null }) =>
    apiFetch<{ id: number }>(`/brain/folders/${v.id}`, json("PATCH", { parent_id: v.parentId })),
  );

export const useDeleteFolder = () =>
  useFolderMutation((id: number) => apiFetch<void>(`/brain/folders/${id}`, { method: "DELETE" }));

export const useMoveContents = () =>
  useFolderMutation((v: { id: number; to: number }) =>
    apiFetch<{ items: number; folders: number }>(`/brain/folders/${v.id}/move-contents`, json("POST", { to: v.to })),
  );

export const useSetVisibility = () =>
  useFolderMutation((v: { id: number; visibility: Visibility }) =>
    apiFetch<void>(`/brain/folders/${v.id}/agent-visible`, json("PUT", { visibility: v.visibility })),
  );

/** File one note or lesson in a folder. */
export const useMoveItem = () =>
  useFolderMutation((v: { kind: ItemKind; id: number; folderId: number }) =>
    apiFetch<void>(
      v.kind === "note" ? `/owner-notes/${v.id}/folder` : `/knowledge/${v.id}/folder`,
      json("PATCH", { folder_id: v.folderId }),
    ),
  );

const suggestionRoute = (v: { kind: ItemKind; id: number }, verb: "accept" | "dismiss") =>
  `/brain/folders/suggestions/${v.kind}/${v.id}/${verb}`;

/** "Move": the daemon files the item in the suggested folder. */
export const useAcceptSuggestion = () =>
  useFolderMutation((v: { kind: ItemKind; id: number }) =>
    apiFetch<void>(suggestionRoute(v, "accept"), { method: "POST" }),
  );

/** "Dismiss": the daemon drops the suggestion and does not propose that folder again. */
export const useDismissSuggestion = () =>
  useFolderMutation((v: { kind: ItemKind; id: number }) =>
    apiFetch<void>(suggestionRoute(v, "dismiss"), { method: "POST" }),
  );
