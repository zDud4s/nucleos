-- Central and nodes, phase 1: every row a node pushes to the central carries the machine that
-- wrote it. The writers do not know about the column; an AFTER INSERT trigger stamps it from
-- `schema_meta['machine.id']`, so no INSERT in the codebase changes.

-- The id must exist before the first stamp, so it is seeded here instead of waiting for
-- `machine_id::get_or_create`. A version 4 UUID in the same shape `auth::generate_uuid_v4`
-- produces (36 chars, '4' at byte 14, variant 8/9/a/b); `INSERT OR IGNORE` keeps an id that
-- `get_or_create` already stored on an install that ran it before this migration.
INSERT OR IGNORE INTO schema_meta (key, value)
VALUES (
    'machine.id',
    lower(
        hex(randomblob(4)) || '-' || hex(randomblob(2)) || '-4' || substr(hex(randomblob(2)), 2)
        || '-' || substr('89ab', 1 + (abs(random()) % 4), 1) || substr(hex(randomblob(2)), 2)
        || '-' || hex(randomblob(6))
    )
);

ALTER TABLE runs ADD COLUMN machine_id TEXT;
ALTER TABLE devtime_sessions ADD COLUMN machine_id TEXT;
ALTER TABLE quota_readings ADD COLUMN machine_id TEXT;
ALTER TABLE workflow_records ADD COLUMN machine_id TEXT;

UPDATE runs SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id') WHERE machine_id IS NULL;
UPDATE devtime_sessions SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id') WHERE machine_id IS NULL;
UPDATE quota_readings SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id') WHERE machine_id IS NULL;
UPDATE workflow_records SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id') WHERE machine_id IS NULL;

CREATE TRIGGER runs_stamp_machine AFTER INSERT ON runs
WHEN NEW.machine_id IS NULL
BEGIN
    UPDATE runs SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id')
    WHERE rowid = NEW.rowid;
END;

CREATE TRIGGER devtime_sessions_stamp_machine AFTER INSERT ON devtime_sessions
WHEN NEW.machine_id IS NULL
BEGIN
    UPDATE devtime_sessions SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id')
    WHERE rowid = NEW.rowid;
END;

CREATE TRIGGER quota_readings_stamp_machine AFTER INSERT ON quota_readings
WHEN NEW.machine_id IS NULL
BEGIN
    UPDATE quota_readings SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id')
    WHERE rowid = NEW.rowid;
END;

CREATE TRIGGER workflow_records_stamp_machine AFTER INSERT ON workflow_records
WHEN NEW.machine_id IS NULL
BEGIN
    UPDATE workflow_records SET machine_id = (SELECT value FROM schema_meta WHERE key = 'machine.id')
    WHERE rowid = NEW.rowid;
END;
