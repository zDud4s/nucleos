-- The job life ceiling must not count time a job only waited for room (no free slot, disk, excluded
-- partner). `waited_secs` is the closed total; `capacity_wait_since` is the open capacity park's start.
ALTER TABLE jobs ADD COLUMN waited_secs INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN capacity_wait_since TEXT;
