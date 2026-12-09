-- Brain folders (spec 2026-12-06 "brain em árvore", §5): one folder tree the owner and the agent
-- organise notes and lessons in. A folder is the item's place only; it never changes scope_* or
-- status, which keep driving what the agent reads.
--
-- DDL plus the seed of the three fixed folders. The fill of `folder_id` on existing rows and the
-- Projects/<scope_id> folders are a background backfill (`brain_folders::register_backfill`),
-- because migrations above 0358 carry DDL only. No CHECK constraints: the vocabularies are
-- enforced in `brain_folders.rs`.

CREATE TABLE brain_folders (
    id            INTEGER PRIMARY KEY,
    parent_id     INTEGER REFERENCES brain_folders(id),
    name          TEXT NOT NULL,
    name_key      TEXT NOT NULL,
    kind          TEXT NOT NULL DEFAULT 'user',
    text          TEXT,
    agent_visible INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);

-- Sibling names are unique ignoring case (`name_key` is the lower-cased name); a top-level folder
-- has parent 0 for the purpose of the index.
CREATE UNIQUE INDEX brain_folders_sibling ON brain_folders (COALESCE(parent_id, 0), name_key);

CREATE TABLE brain_folder_events (
    id        INTEGER PRIMARY KEY,
    folder_id INTEGER,
    item_kind TEXT,
    item_id   INTEGER,
    kind      TEXT NOT NULL,
    detail    TEXT,
    who       TEXT NOT NULL,
    at        TEXT NOT NULL
);

ALTER TABLE owner_notes ADD COLUMN folder_id INTEGER;
ALTER TABLE knowledge ADD COLUMN folder_id INTEGER;

CREATE INDEX owner_notes_folder ON owner_notes (folder_id);
CREATE INDEX knowledge_folder ON knowledge (folder_id);

-- The fixed folders. Idempotent through the sibling index.
INSERT OR IGNORE INTO brain_folders (parent_id, name, name_key, kind, created_at, updated_at)
VALUES (NULL, 'Inbox', 'inbox', 'inbox', strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'), strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'));
INSERT OR IGNORE INTO brain_folders (parent_id, name, name_key, kind, created_at, updated_at)
VALUES (NULL, 'Projects', 'projects', 'root', strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'), strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'));
INSERT OR IGNORE INTO brain_folders (parent_id, name, name_key, kind, created_at, updated_at)
VALUES (NULL, 'General', 'general', 'root', strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'), strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'));
