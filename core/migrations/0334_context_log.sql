-- Central and nodes, phase 2: the central's append-only log of replicated context items.
--
-- `central_seq` is the order the central received them in; a node pulls by it (`after_seq`).
-- `item_id` is the entry id (kind `context_entry`) or the file version id (kind `context_file`);
-- it is UNIQUE, so a replayed item is a no-op. `fork` is used by files and is 0 for entries.
-- `origin_machine_id` is the authenticated machine that pushed the item (or the central's own),
-- never what the payload claims.
CREATE TABLE context_log (
    central_seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    project_uid       TEXT NOT NULL,
    kind              TEXT NOT NULL,
    item_id           TEXT NOT NULL UNIQUE,
    origin_machine_id TEXT NOT NULL,
    payload           TEXT NOT NULL,
    fork              INTEGER NOT NULL DEFAULT 0,
    received_at       TEXT NOT NULL
);

CREATE INDEX context_log_project_seq ON context_log (project_uid, central_seq);
