-- Central and nodes, phase 1 fix (ticket #221): keep the outbox `seq` monotonic across acks even
-- when changes outrun the clock.
--
-- 0327 starts a row at the unix time in ms and bumps a queued row by `seq + 1`. Several changes inside
-- one millisecond therefore leave `seq` ahead of the clock (t0+3); the ack then deletes the row and
-- the next change restarts at `now_ms`, which can be <= the seq the central already stored, so the
-- central dropped it. `outbox_hwm` keeps, per source row, the highest seq ever assigned (it survives
-- the ack), and a new assignment is MAX(now_ms, hwm + 1); a queued row is still bumped by `seq + 1`.

CREATE TABLE outbox_hwm (
    kind      TEXT NOT NULL,
    source_id TEXT NOT NULL,
    seq       INTEGER NOT NULL,
    PRIMARY KEY (kind, source_id)
);

-- Rows queued right now keep their seq as the floor.
INSERT INTO outbox_hwm (kind, source_id, seq) SELECT kind, source_id, seq FROM outbox WHERE true;

DROP TRIGGER runs_outbox_insert;
DROP TRIGGER runs_outbox_update;
DROP TRIGGER devtime_sessions_outbox_insert;
DROP TRIGGER devtime_sessions_outbox_update;
DROP TRIGGER quota_readings_outbox_insert;
DROP TRIGGER quota_readings_outbox_update;
DROP TRIGGER quota_history_outbox_insert;
DROP TRIGGER workflow_records_outbox_insert;

-- runs: source id is the run id.
CREATE TRIGGER runs_outbox_insert AFTER INSERT ON runs
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('runs', CAST(NEW.id AS TEXT),
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'runs' AND source_id = CAST(NEW.id AS TEXT)), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'runs' AND source_id = CAST(NEW.id AS TEXT)
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

CREATE TRIGGER runs_outbox_update AFTER UPDATE OF
    status, completed_at, cost_usd, input_tokens, output_tokens, cache_read_tokens,
    cache_creation_tokens, num_turns, thought_tokens, model, runner, session_id, gate_status,
    model_watch, model_requested_at, account_id, imported_at
ON runs
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('runs', CAST(NEW.id AS TEXT),
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'runs' AND source_id = CAST(NEW.id AS TEXT)), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'runs' AND source_id = CAST(NEW.id AS TEXT)
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

-- devtime_sessions: source id is the session id.
CREATE TRIGGER devtime_sessions_outbox_insert AFTER INSERT ON devtime_sessions
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('devtime_sessions', NEW.session_id,
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'devtime_sessions' AND source_id = NEW.session_id), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'devtime_sessions' AND source_id = NEW.session_id
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

CREATE TRIGGER devtime_sessions_outbox_update AFTER UPDATE OF updated_at, dirty ON devtime_sessions
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('devtime_sessions', NEW.session_id,
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'devtime_sessions' AND source_id = NEW.session_id), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'devtime_sessions' AND source_id = NEW.session_id
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

-- quota_readings: source id is `provider|window_name`.
CREATE TRIGGER quota_readings_outbox_insert AFTER INSERT ON quota_readings
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_readings', NEW.provider || '|' || NEW.window_name,
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'quota_readings' AND source_id = NEW.provider || '|' || NEW.window_name), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'quota_readings' AND source_id = NEW.provider || '|' || NEW.window_name
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

CREATE TRIGGER quota_readings_outbox_update AFTER UPDATE OF
    used_fraction, resets_at, fidelity, stale, read_at
ON quota_readings
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_readings', NEW.provider || '|' || NEW.window_name,
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'quota_readings' AND source_id = NEW.provider || '|' || NEW.window_name), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'quota_readings' AND source_id = NEW.provider || '|' || NEW.window_name
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

-- quota_history: append-only. Source id is `provider|window_name|recorded_at`.
CREATE TRIGGER quota_history_outbox_insert AFTER INSERT ON quota_history
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_history', NEW.provider || '|' || NEW.window_name || '|' || NEW.recorded_at,
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'quota_history' AND source_id = NEW.provider || '|' || NEW.window_name || '|' || NEW.recorded_at), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'quota_history' AND source_id = NEW.provider || '|' || NEW.window_name || '|' || NEW.recorded_at
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;

-- workflow_records: append-only. Source id is the record id.
CREATE TRIGGER workflow_records_outbox_insert AFTER INSERT ON workflow_records
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('workflow_records', CAST(NEW.id AS TEXT),
            MAX(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                COALESCE((SELECT seq FROM outbox_hwm WHERE kind = 'workflow_records' AND source_id = CAST(NEW.id AS TEXT)), 0) + 1),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
    INSERT INTO outbox_hwm (kind, source_id, seq)
    SELECT kind, source_id, seq FROM outbox WHERE kind = 'workflow_records' AND source_id = CAST(NEW.id AS TEXT)
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = excluded.seq;
END;
