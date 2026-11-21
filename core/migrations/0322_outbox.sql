-- Central and nodes, phase 1: the node's outbox. Every replicated row change is queued here by a
-- trigger, inside the writer's own transaction, so a change can neither be lost (a crash between the
-- write and a separate enqueue) nor announced without having happened (a rolled-back write leaves no
-- outbox row). A later sender pushes the queue to the central and acknowledges by `(kind,
-- source_id, seq)`.
--
-- `seq` counts the changes of one source row since it was queued. A row changed again while a push
-- is in flight gets a higher seq, so the ack of the older push (matching the old seq) deletes
-- nothing and the newer state is pushed again.
--
-- The triggers only fire once the node has joined a central (`schema_meta['central.link']`): a
-- standalone install queues nothing. The rows that exist when the node joins are queued once by
-- `outbox::enqueue_history`.
--
-- The UPDATE triggers name their columns. `runs` streams stdout, stderr and thought for the whole
-- life of a run, and the machine-id stamping triggers (0320) update `machine_id` right after an
-- insert; neither may re-enqueue a row.

CREATE TABLE outbox (
    kind        TEXT NOT NULL,
    source_id   TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT,
    enqueued_at TEXT NOT NULL,
    PRIMARY KEY (kind, source_id)
);

CREATE INDEX outbox_by_age ON outbox (enqueued_at);

-- runs: source id is the run id.
CREATE TRIGGER runs_outbox_insert AFTER INSERT ON runs
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('runs', CAST(NEW.id AS TEXT), 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

CREATE TRIGGER runs_outbox_update AFTER UPDATE OF
    status, completed_at, cost_usd, input_tokens, output_tokens, cache_read_tokens,
    cache_creation_tokens, num_turns, thought_tokens, model, runner, session_id, gate_status,
    model_watch, model_requested_at, account_id, imported_at
ON runs
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('runs', CAST(NEW.id AS TEXT), 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

-- devtime_sessions: source id is the session id. The derived rows (spans, messages, turns,
-- findings) are rewritten when a session is re-parsed, which always touches `updated_at`/`dirty`.
CREATE TRIGGER devtime_sessions_outbox_insert AFTER INSERT ON devtime_sessions
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('devtime_sessions', NEW.session_id, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

CREATE TRIGGER devtime_sessions_outbox_update AFTER UPDATE OF updated_at, dirty ON devtime_sessions
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('devtime_sessions', NEW.session_id, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

-- quota_readings: one row per provider window, replaced in place by `quota::record`'s upsert, so
-- an UPDATE re-enqueues. Source id is `provider|window_name`.
CREATE TRIGGER quota_readings_outbox_insert AFTER INSERT ON quota_readings
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_readings', NEW.provider || '|' || NEW.window_name, 1,
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

CREATE TRIGGER quota_readings_outbox_update AFTER UPDATE OF
    used_fraction, resets_at, fidelity, stale, read_at
ON quota_readings
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_readings', NEW.provider || '|' || NEW.window_name, 1,
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

-- quota_history: append-only, so INSERT only. Source id is `provider|window_name|recorded_at`
-- (the table's unique key). It carries no machine_id: the central knows the node from its device.
CREATE TRIGGER quota_history_outbox_insert AFTER INSERT ON quota_history
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_history', NEW.provider || '|' || NEW.window_name || '|' || NEW.recorded_at, 1,
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;

-- workflow_records: append-only. Source id is the record id.
CREATE TRIGGER workflow_records_outbox_insert AFTER INSERT ON workflow_records
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('workflow_records', CAST(NEW.id AS TEXT), 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = seq + 1, attempts = 0;
END;
