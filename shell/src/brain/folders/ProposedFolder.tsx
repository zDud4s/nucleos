import { useFolderSuggestions, useFolderTree, useMoveItem } from "../../data/brain-folders";
import { folderName } from "./folder-model";
import { MoveTo } from "./MoveTo";
import "./folders.css";

/**
 * Where a lesson waiting for approval is proposed to live, with a way to change it.
 *
 * It draws nothing while the suggestions or the tree cannot be read, or when the lesson has no
 * suggestion: an approval never waits on a folder.
 */
export function ProposedFolder({ lessonId, title }: { lessonId: number; title: string }) {
  const tree = useFolderTree();
  const suggestions = useFolderSuggestions();
  const move = useMoveItem();
  const suggestion = suggestions.data?.find((s) => s.item_kind === "lesson" && s.item_id === lessonId);
  const folders = tree.data?.folders;
  if (suggestion === undefined || folders === undefined) return null;
  const target = folders.find((f) => f.id === suggestion.folder_id);
  if (target === undefined) return null;
  return (
    <span className="folders-proposed">
      <span className="folders-chip">→ {folderName(target)}</span>
      <MoveTo
        label={`Change folder of ${title}`}
        text="Change folder"
        folders={folders.filter((f) => f.kind !== "inbox")}
        exclude={new Set([target.id])}
        disabled={move.isPending}
        onPick={(folderId) => move.mutate({ kind: "lesson", id: lessonId, folderId })}
      />
    </span>
  );
}
