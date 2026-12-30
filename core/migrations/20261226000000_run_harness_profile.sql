-- run_harness_profile
-- Which harness a tree node run was launched with: the ordered prompt block
-- list plus builder version. NULL for runs that are not tree node launches.
-- Appended after 0154's large columns: moving them needs another table rebuild.
ALTER TABLE runs ADD COLUMN harness_profile TEXT;
ALTER TABLE runs ADD COLUMN harness_version INTEGER;
