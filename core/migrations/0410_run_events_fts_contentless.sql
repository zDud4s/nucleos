-- G7: run_events_fts becomes a CONTENTLESS index fed by a short searchable text (DDL only).
--
-- Until now the index was external-content over run_events.payload, so its size followed the whole
-- stdout. The index now holds terms of a bounded text derived from the payload: every string value
-- of the event's JSON (not its keys), minus ids/signatures/base64 blobs, each value cut at 1000
-- chars and the whole at 4000. A payload that is not JSON contributes its first 4000 chars. The
-- column keeps the name `payload`; the table keeps its name, so `MATCH` queries (runs::api search)
-- are unchanged and only ever read `rowid`.
--
-- contentless_delete=1 (SQLite 3.43+) lets a trigger remove an entry by rowid alone.
-- The same text expression lives in fts_kinds.rs (`SEARCH_TEXT_SQL`) for the backfill; a test pins
-- that the two agree.
--
-- The old index is renamed, not dropped: dropping hundreds of MB would hold the write lock at
-- startup. The background backfill `fts_search_text_fill` (fts_kinds.rs) fills the new index from
-- existing rows and then drops `run_events_fts_old`.
DROP TRIGGER IF EXISTS run_events_fts_insert;
DROP TRIGGER IF EXISTS run_events_fts_delete;
DROP TRIGGER IF EXISTS run_events_fts_update;

ALTER TABLE run_events_fts RENAME TO run_events_fts_old;

CREATE VIRTUAL TABLE run_events_fts USING fts5(
    payload,
    content='',
    contentless_delete=1,
    tokenize='unicode61'
);

CREATE TRIGGER run_events_fts_insert AFTER INSERT ON run_events
WHEN new.kind NOT IN ('system', 'stream_event', 'rate_limit_event') BEGIN
    INSERT INTO run_events_fts (rowid, payload) VALUES (new.id, CASE WHEN json_valid(new.payload)
        THEN substr(COALESCE((SELECT group_concat(substr(t.value, 1, 1000), ' ') FROM json_tree(new.payload) t
            WHERE t.type = 'text' AND COALESCE(t.key, '') NOT IN ('signature', 'data', 'id', 'tool_use_id', 'uuid', 'session_id')), ''), 1, 4000)
        ELSE substr(new.payload, 1, 4000) END);
END;

CREATE TRIGGER run_events_fts_delete AFTER DELETE ON run_events BEGIN
    DELETE FROM run_events_fts WHERE rowid = old.id;
END;

CREATE TRIGGER run_events_fts_update AFTER UPDATE ON run_events BEGIN
    DELETE FROM run_events_fts WHERE rowid = old.id;
    INSERT INTO run_events_fts (rowid, payload)
    SELECT new.id, CASE WHEN json_valid(new.payload)
        THEN substr(COALESCE((SELECT group_concat(substr(t.value, 1, 1000), ' ') FROM json_tree(new.payload) t
            WHERE t.type = 'text' AND COALESCE(t.key, '') NOT IN ('signature', 'data', 'id', 'tool_use_id', 'uuid', 'session_id')), ''), 1, 4000)
        ELSE substr(new.payload, 1, 4000) END
    WHERE new.kind NOT IN ('system', 'stream_event', 'rate_limit_event');
END;
