-- The base path of the files of the detached job running a brokered unit (lock, pid, log, exit).
-- NULL for a unit run as a plain child of the daemon. A restart reads it to reattach or adopt.
ALTER TABLE verify_runs ADD COLUMN job TEXT;
