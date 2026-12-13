import { useState } from "react";
import type { FolderNode } from "../../data/brain-folders";
import { Button, Select } from "../../ui";
import { folderName } from "./folder-model";

/**
 * "Move to...": a button that turns into the list of folders it can go to. Picking one is the move.
 * `label` is the whole accessible name up to "to" ("Move Ship notes"). `exclude` holds the folders that would be wrong (the thing itself and, for a folder, what is below it).
 */
export function MoveTo({
  label,
  folders,
  exclude,
  onPick,
  disabled,
  text = "Move to...",
}: {
  label: string;
  folders: FolderNode[];
  exclude: Set<number>;
  onPick: (folderId: number) => void;
  disabled?: boolean;
  text?: string;
}) {
  const [open, setOpen] = useState(false);
  if (!open) {
    return (
      <Button variant="quiet" disabled={disabled} onClick={() => setOpen(true)}>
        {text}
      </Button>
    );
  }
  return (
    <Select
      density="sm"
      aria-label={`${label} to`}
      value=""
      autoFocus
      onBlur={() => setOpen(false)}
      onChange={(event) => {
        const id = Number(event.target.value);
        setOpen(false);
        if (Number.isFinite(id) && event.target.value !== "") onPick(id);
      }}
    >
      <option value="" disabled>
        Choose a folder
      </option>
      {folders
        .filter((f) => !exclude.has(f.id))
        .map((f) => (
          <option key={f.id} value={f.id}>
            {folderName(f)}
          </option>
        ))}
    </Select>
  );
}
