-- Lines a node changed (added + deleted against the base of its branch), measured when the node
-- closes. NULL means "not measured" (no worktree, git failed): the context-fit signal o3 abstains.
-- DDL only; nothing is backfilled.
ALTER TABLE work_nodes ADD COLUMN changed_lines INTEGER;
