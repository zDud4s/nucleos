import { useFolderSuggestions, useFolderTree, useMoveItem } from "../../data/brain-folders";
import { folderName } from "./folder-model";
import { MoveTo } from "./MoveTo";
import "./folders.css";

/**
 * Where a lesson waiting for approval is proposed to live, with a way to change it.
 *
 * The folder is the distiller's suggestion, or the folder an agent filed the lesson in (`brain_write`).
 * It draws nothing while the tree cannot be read, or when the lesson has neither: an approval never
 * waits on a folder.
 */
export function ProposedFolder({ lessonId, title }: { lessonId: number; title: string }) {
  const tree = useFolderTree();
  const suggestions = useFolderSuggestions();
  const move = useMoveItem();
  const suggestion = suggestions.data?.find((s) => s.item_kind === "lesson" && s.item_id === lessonId);
  const folders = tree.data?.folders;
  // A lesson an agent proposed is already filed: its own folder is the proposal.
  const filedIn = tree.data?.items.find((i) => i.kind === "lesson" && i.id === lessonId)?.folder_id;
  // Once the lesson is filed outside the Inbox, a suggestion still listed for it is stale.
  const unfiled = filedIn === undefined || filedIn === tree.data?.inbox_id;
  const folderId = unfiled ? (suggestion?.folder_id ?? filedIn) : filedIn;
  if (folderId === undefined || folders === undefined) return null;
  const target = folders.find((f) => f.id === folderId);
  if (target === undefined) return null;
  return (
    <span className="folders-proposed">
      <span className="folders-chip">→ {folderName(target)}</span>
      <MoveTo
        label={`Change folder of ${title}`}
        text="Change folder"
        folders={folders.filter((f) => f.kind !== "inbox")}
        // Where the lesson is, not where it is proposed: a merely suggested folder can still be picked.
        exclude={new Set([filedIn ?? target.id])}
        disabled={move.isPending}
        onPick={(folderId) => move.mutate({ kind: "lesson", id: lessonId, folderId })}
      />
    </span>
  );
}
