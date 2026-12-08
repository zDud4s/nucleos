-- The findings a reviewer node returns, as data (phase 2 spec §4 R12): one row per finding, so the
-- daemon can list them by tree job instead of anyone re-reading handoff prose.
--
-- A node's findings are replaced as a set per (node, run): recording the same report again, or a
-- corrected one, leaves exactly the rows of the last report and never doubles them.

CREATE TABLE tree_node_findings (
    node_id    TEXT    NOT NULL,
    run_id     TEXT    NOT NULL,
    idx        INTEGER NOT NULL,
    job_id     TEXT    NOT NULL,
    text       TEXT    NOT NULL,
    created_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (node_id, run_id, idx)
) WITHOUT ROWID;

CREATE INDEX tree_node_findings_job ON tree_node_findings (job_id, node_id, idx);
