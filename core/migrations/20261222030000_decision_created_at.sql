-- `decisions.at` is overwritten with the answer time when a decision is answered, so the time a
-- question was opened was lost and "how long did it park work" could not be measured.
-- `created_at` is the time the row was opened: set once on insert (every insert site, via the
-- trigger below) and never rewritten by an answer. Who answered stays in `origin`, which an answer
-- replaces with its channel (`conductor`, `auto_default`, `shell`, ...).
-- Rows answered before this column have no recoverable opening time and keep NULL; open and
-- obsolete rows never had `at` rewritten, so it is their opening time; the background fill
-- `decisions::register_backfill` copies `at` into them.
ALTER TABLE decisions ADD COLUMN created_at TEXT;

CREATE TRIGGER decisions_created_at_on_insert AFTER INSERT ON decisions
WHEN NEW.created_at IS NULL
BEGIN
    UPDATE decisions SET created_at = NEW.at WHERE rowid = NEW.rowid;
END;
