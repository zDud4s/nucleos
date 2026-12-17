-- Brain folders F4: folder suggestions for items in the Inbox, derived from accepted themes.
-- Rebuilt by `brain_folders::suggestions::recompute`; nothing moves until the owner accepts one.
-- No note text, and no CHECK constraints (the values are written by one module).
CREATE TABLE IF NOT EXISTS brain_folder_suggestions (
    item_kind  TEXT NOT NULL,     -- note | lesson
    item_id    INTEGER NOT NULL,
    folder_id  INTEGER NOT NULL,
    theme_id   INTEGER,
    score      REAL NOT NULL,     -- share of the theme's filed members that are in folder_id
    created_at TEXT NOT NULL,
    PRIMARY KEY (item_kind, item_id)
);
