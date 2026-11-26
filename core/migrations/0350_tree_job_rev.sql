-- A revision counter per tree job, so a reader can tell with one tiny indexed read whether the row
-- (manifest included, up to 260 KB of JSON) changed since it last parsed it.
--
-- The counter lives in its own table, not a `tree_jobs` column: a column after `manifest` is stored
-- behind the manifest's overflow pages, and reading it would walk them. Triggers bump it on every
-- insert and update of the row, whichever code path wrote, so no writer has to remember to. A delete
-- leaves the counter in place, so a job id that is deleted and inserted again never repeats a
-- revision an earlier incarnation had.

CREATE TABLE tree_job_rev (
    id  TEXT PRIMARY KEY,
    rev INTEGER NOT NULL
) WITHOUT ROWID;

INSERT INTO tree_job_rev (id, rev) SELECT id, 1 FROM tree_jobs WHERE true;

CREATE TRIGGER tree_job_rev_insert AFTER INSERT ON tree_jobs BEGIN
    INSERT INTO tree_job_rev (id, rev) VALUES (NEW.id, 1)
    ON CONFLICT(id) DO UPDATE SET rev = rev + 1;
END;

CREATE TRIGGER tree_job_rev_update AFTER UPDATE ON tree_jobs BEGIN
    INSERT INTO tree_job_rev (id, rev) VALUES (NEW.id, 1)
    ON CONFLICT(id) DO UPDATE SET rev = rev + 1;
END;
