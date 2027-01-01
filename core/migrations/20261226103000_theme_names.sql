-- Short theme names with a one-line description.
-- description: one line about the theme; like the name, never text of an owner note.
-- name_source: 'derived' (built from member titles), 'model', or 'owner' (rename, or accept with a
--   name: never overwritten). NULL: a row older than this column, classified by the daemon.
-- name_attempted_at: when a model was last asked to name the theme.
ALTER TABLE themes ADD COLUMN description TEXT;
ALTER TABLE themes ADD COLUMN name_source TEXT;
ALTER TABLE themes ADD COLUMN name_attempted_at TEXT;
