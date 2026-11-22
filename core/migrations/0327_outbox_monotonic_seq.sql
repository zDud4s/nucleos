-- Central and nodes, phase 1 fix: make the outbox `seq` monotonic across acks.
--
-- 0323 started every fresh outbox row at seq 1 and the ack deletes the row, so a source row changed
-- again after an ack was queued with a seq lower than the one the central had stored, and the
-- central (which keeps a state row only when `seq >=` its stored one) dropped the change while still
-- acknowledging it. A new row now starts at the current unix time in milliseconds, and a change to a
-- queued row takes the greater of `seq + 1` and that time, so seq never goes backwards for a source
-- row (barring a clock set back by more than the time between two changes).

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
    VALUES ('runs', CAST(NEW.id AS TEXT), CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

CREATE TRIGGER runs_outbox_update AFTER UPDATE OF
    status, completed_at, cost_usd, input_tokens, output_tokens, cache_read_tokens,
    cache_creation_tokens, num_turns, thought_tokens, model, runner, session_id, gate_status,
    model_watch, model_requested_at, account_id, imported_at
ON runs
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('runs', CAST(NEW.id AS TEXT), CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

-- devtime_sessions: source id is the session id. The derived rows (spans, messages, turns,
-- findings) are rewritten when a session is re-parsed, which always touches `updated_at`/`dirty`.
CREATE TRIGGER devtime_sessions_outbox_insert AFTER INSERT ON devtime_sessions
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('devtime_sessions', NEW.session_id, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

CREATE TRIGGER devtime_sessions_outbox_update AFTER UPDATE OF updated_at, dirty ON devtime_sessions
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('devtime_sessions', NEW.session_id, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

-- quota_readings: one row per provider window, replaced in place by `quota::record`'s upsert, so
-- an UPDATE re-enqueues. Source id is `provider|window_name`.
CREATE TRIGGER quota_readings_outbox_insert AFTER INSERT ON quota_readings
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_readings', NEW.provider || '|' || NEW.window_name, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

CREATE TRIGGER quota_readings_outbox_update AFTER UPDATE OF
    used_fraction, resets_at, fidelity, stale, read_at
ON quota_readings
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_readings', NEW.provider || '|' || NEW.window_name, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

-- quota_history: append-only, so INSERT only. Source id is `provider|window_name|recorded_at`
-- (the table's unique key). It carries no machine_id: the central knows the node from its device.
CREATE TRIGGER quota_history_outbox_insert AFTER INSERT ON quota_history
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('quota_history', NEW.provider || '|' || NEW.window_name || '|' || NEW.recorded_at, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;

-- workflow_records: append-only. Source id is the record id.
CREATE TRIGGER workflow_records_outbox_insert AFTER INSERT ON workflow_records
WHEN EXISTS (SELECT 1 FROM schema_meta WHERE key = 'central.link')
BEGIN
    INSERT INTO outbox (kind, source_id, seq, enqueued_at)
    VALUES ('workflow_records', CAST(NEW.id AS TEXT), CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (kind, source_id) DO UPDATE SET seq = MAX(seq + 1, excluded.seq), attempts = 0;
END;
