-- Central and nodes, phase 2: the active holder of each project.
--
-- The central names, per project uid, the one machine that holds it now and a monotonic epoch that
-- a compare-and-swap move bumps (no last-active clock: the holder moves only by an explicit take).
CREATE TABLE project_holders (
    project_uid TEXT PRIMARY KEY,
    machine_id  TEXT NOT NULL,
    epoch       INTEGER NOT NULL
);

-- Projects the registry already knew: the machine seen first holds it, at epoch 1.
INSERT INTO project_holders (project_uid, machine_id, epoch)
SELECT p.project_uid,
       (SELECT n.machine_id FROM central_project_nodes n WHERE n.project_uid = p.project_uid
        ORDER BY n.last_seen, n.machine_id LIMIT 1),
       1
FROM central_projects p
WHERE EXISTS (SELECT 1 FROM central_project_nodes n WHERE n.project_uid = p.project_uid);

-- A node's copy of the holders it last read from its central, replaced with `registry_copy`.
CREATE TABLE holder_copy (
    project_uid TEXT PRIMARY KEY,
    machine_id  TEXT NOT NULL,
    epoch       INTEGER NOT NULL,
    synced_at   TEXT NOT NULL
);
