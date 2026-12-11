-- Sandbox phase 2e: a unit repo is recreated when the sandbox arms, and it runs as one pinned
-- account, so the row of its tree has to say which one.
--
-- An ADD COLUMN and nothing else, so no row is rewritten: every tree recorded before this is a
-- legacy `git worktree add` tree and keeps a NULL pin ("no account pinned yet"), which is exactly
-- what the arming step reads as "recreate me, do not inherit me".
ALTER TABLE worktrees ADD COLUMN pinned_account TEXT;
