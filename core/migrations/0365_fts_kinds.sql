-- run_events_fts indexes only the kinds a search can use (DDL only).
--
-- The only query that MATCHes the index is the run search (`runs::api`), and it asks "what did the
-- trajectory say": it is kind-agnostic, so the kinds left out are the ones that carry no words a
-- person searches for — `system` (init/hook metadata), `stream_event` (partial deltas of text the
-- `assistant` event carries whole) and `rate_limit_event`. Every other kind stays indexed.
--
-- The delete/update triggers drop an entry only when the index HAS it (the fts5 docsize shadow
-- table), because an external-content 'delete' of a row that was never indexed corrupts the index.
-- Rows of the left-out kinds indexed before this migration are purged by the background backfill
-- `fts_kinds_purge` (fts_kinds.rs), not here.
DROP TRIGGER IF EXISTS run_events_fts_insert;
DROP TRIGGER IF EXISTS run_events_fts_delete;
DROP TRIGGER IF EXISTS run_events_fts_update;

CREATE TRIGGER run_events_fts_insert AFTER INSERT ON run_events
WHEN new.kind NOT IN ('system', 'stream_event', 'rate_limit_event') BEGIN
    INSERT INTO run_events_fts (rowid, payload) VALUES (new.id, new.payload);
END;

CREATE TRIGGER run_events_fts_delete AFTER DELETE ON run_events
WHEN EXISTS (SELECT 1 FROM run_events_fts_docsize WHERE id = old.id) BEGIN
    INSERT INTO run_events_fts (run_events_fts, rowid, payload)
    VALUES ('delete', old.id, old.payload);
END;

CREATE TRIGGER run_events_fts_update AFTER UPDATE ON run_events BEGIN
    INSERT INTO run_events_fts (run_events_fts, rowid, payload)
    SELECT 'delete', old.id, old.payload
    WHERE EXISTS (SELECT 1 FROM run_events_fts_docsize WHERE id = old.id);
    INSERT INTO run_events_fts (rowid, payload)
    SELECT new.id, new.payload
    WHERE new.kind NOT IN ('system', 'stream_event', 'rate_limit_event');
END;
