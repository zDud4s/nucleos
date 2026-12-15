import {
  useAcceptSuggestion,
  useDismissSuggestion,
  type FolderNode,
  type FolderSuggestion,
} from "../../data/brain-folders";
import { Button, Disclosure } from "../../ui";
import { folderName } from "./folder-model";

/**
 * "→ <folder>": where the Brain would file this item. Move files it there in one click; Dismiss
 * (kept in a Disclosure, because it is the rarer answer) drops the suggestion and remembers it.
 */
export function SuggestionChip({
  suggestion,
  folders,
  title,
}: {
  suggestion: FolderSuggestion;
  folders: FolderNode[];
  title: string;
}) {
  const accept = useAcceptSuggestion();
  const dismiss = useDismissSuggestion();
  const target = folders.find((f) => f.id === suggestion.folder_id);
  if (target === undefined) return null;
  const busy = accept.isPending || dismiss.isPending;
  const ref = { kind: suggestion.item_kind, id: suggestion.item_id };
  const acceptRef = { ...ref, folderId: suggestion.folder_id };
  return (
    <span className="folders-suggestion">
      <span className="folders-chip" title={`Suggested folder for ${title}`}>
        → {folderName(target)}
      </span>
      <Button variant="approve" disabled={busy} aria-label={`Move ${title} to ${folderName(target)}`} onClick={() => accept.mutate(acceptRef)}>
        Move
      </Button>
      <Disclosure label="More">
        <Button variant="quiet" disabled={busy} aria-label={`Dismiss suggestion for ${title}`} onClick={() => dismiss.mutate(ref)}>
          Dismiss
        </Button>
      </Disclosure>
    </span>
  );
}
