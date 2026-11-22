-- Central and nodes, phase 1: every row a node pushes to the central carries the machine that
-- wrote it. The writers do not know about the column; an AFTER INSERT trigger stamps it from
-- `schema_meta['machine.id']`, so no INSERT in the codebase changes.

-- The id is deliberately NOT seeded here: a migrated database is cloned (test templates, copies),
-- and a SQL seed would give every clone the same id. `machine_id::get_or_create` creates it at
-- daemon startup and stamps the rows that are still NULL; until then the triggers stamp NULL.
-- The UPDATEs below only cover an install whose id already exists (a NULL subquery is a no-op).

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
