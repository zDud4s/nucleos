-- Central and nodes, phase 1: the quota and devtime figures of this machine and of every node,
-- one shape. `unified_runs` (0324) is the same idea for runs; these live apart because they need
-- kinds only the analytics screens read.
--
-- `quota_history` is not stamped with a machine id (0321 stamps four tables only), so its native
-- rows take this daemon's id from `schema_meta`. The views only read `replica_rows`, which is empty
-- on a node and on a central nobody joined: there every view equals its native table.

CREATE VIEW unified_quota_history AS
SELECT (SELECT value FROM schema_meta WHERE key = 'machine.id') AS machine_id,
       provider, window_name, used_fraction, resets_at, fidelity, stale, recorded_at
FROM quota_history
UNION ALL
SELECT machine_id,
       json_extract(payload, '$.provider'),
       json_extract(payload, '$.window_name'),
       json_extract(payload, '$.used_fraction'),
       json_extract(payload, '$.resets_at'),
       json_extract(payload, '$.fidelity'),
       json_extract(payload, '$.stale'),
       json_extract(payload, '$.recorded_at')
FROM replica_rows WHERE kind = 'quota_history';

-- Kept per machine: two machines' readings of one provider window are never merged.
CREATE VIEW unified_quota_readings AS
SELECT COALESCE(machine_id, (SELECT value FROM schema_meta WHERE key = 'machine.id')) AS machine_id,
       provider, window_name, used_fraction, resets_at, fidelity, stale, read_at
FROM quota_readings
UNION ALL
SELECT machine_id,
       json_extract(payload, '$.provider'),
       json_extract(payload, '$.window_name'),
       json_extract(payload, '$.used_fraction'),
       json_extract(payload, '$.resets_at'),
       json_extract(payload, '$.fidelity'),
       json_extract(payload, '$.stale'),
       json_extract(payload, '$.read_at')
FROM replica_rows WHERE kind = 'quota_readings';

CREATE VIEW unified_devtime_sessions AS
SELECT COALESCE(machine_id, (SELECT value FROM schema_meta WHERE key = 'machine.id')) AS machine_id,
       session_id, project_id, started_at, ended_at
FROM devtime_sessions
UNION ALL
SELECT machine_id, source_id,
       json_extract(payload, '$.project_id'),
       json_extract(payload, '$.started_at'),
       json_extract(payload, '$.ended_at')
FROM replica_rows WHERE kind = 'devtime_sessions';
