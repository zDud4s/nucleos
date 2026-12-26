-- The trees a ticket is bound to (see task_claims/tree_binding.rs). An owner approval on a ticket
-- reaches the runs of these trees whoever holds the ticket, or nobody. Rows leave with the ticket,
-- or when the holder itself releases it.
CREATE TABLE task_claim_trees (
    task_id     INTEGER NOT NULL REFERENCES task_claims (id) ON DELETE CASCADE,
    tree_job_id TEXT    NOT NULL,
    bound_at    TEXT    NOT NULL,
    PRIMARY KEY (task_id, tree_job_id)
);

-- Seed from the claims the event log holds: these events name a run or a job that held the ticket.
-- A holder that gave the ticket back on its own (any 'released' note but the daemon's two) is left out.
INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at)
SELECT e.task_id, COALESCE(n.tree_job_id, t.id), MIN(e.at)
  FROM task_claim_events e
  JOIN work_nodes n
    ON n.run_id = e.holder_id
    OR n.id IN (SELECT node_id FROM work_node_runs WHERE run_id = CAST(e.holder_id AS INTEGER))
  LEFT JOIN tree_jobs t ON t.root_node_id = n.id
 WHERE e.holder_kind = 'run'
   AND e.event IN ('claimed', 'released', 'taken_over', 'expired_reclaimed')
   AND COALESCE(n.tree_job_id, t.id) IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM task_claim_events x
                    WHERE x.task_id = e.task_id AND x.holder_kind = e.holder_kind
                      AND x.holder_id = e.holder_id AND x.event = 'released'
                      AND x.note NOT IN ('owner finished without task_done',
                                         'owner finished before the daemon restarted'))
 GROUP BY 1, 2;

INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at)
SELECT e.task_id, t.id, MIN(e.at)
  FROM task_claim_events e
  JOIN tree_jobs t ON t.id = e.holder_id
 WHERE e.holder_kind = 'job'
   AND e.event IN ('claimed', 'released', 'taken_over', 'expired_reclaimed')
   AND NOT EXISTS (SELECT 1 FROM task_claim_events x
                    WHERE x.task_id = e.task_id AND x.holder_kind = e.holder_kind
                      AND x.holder_id = e.holder_id AND x.event = 'released'
                      AND x.note NOT IN ('owner finished without task_done',
                                         'owner finished before the daemon restarted'))
 GROUP BY 1, 2;

-- The current holders: after a takeover the events name only the previous one.
INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at)
SELECT c.id, COALESCE(n.tree_job_id, t.id), COALESCE(c.claimed_at, c.created_at)
  FROM task_claims c
  JOIN work_nodes n
    ON n.run_id = c.holder_id
    OR n.id IN (SELECT node_id FROM work_node_runs WHERE run_id = CAST(c.holder_id AS INTEGER))
  LEFT JOIN tree_jobs t ON t.root_node_id = n.id
 WHERE c.status = 'claimed' AND c.holder_kind = 'run'
   AND COALESCE(n.tree_job_id, t.id) IS NOT NULL;

INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at)
SELECT c.id, t.id, COALESCE(c.claimed_at, c.created_at)
  FROM task_claims c
  JOIN tree_jobs t ON t.id = c.holder_id
 WHERE c.status = 'claimed' AND c.holder_kind = 'job';

-- The tree of the run whose report created the ticket (the report stamped as the ticket is); never an
-- approved ticket. Only the newest 50 reports are kept, so a pruned creating report seeds nothing.
INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at)
SELECT r.task_id, COALESCE(n.tree_job_id, t.id), r.at
  FROM task_claim_reports r
  JOIN task_claims c ON c.id = r.task_id AND c.created_at = r.at
  JOIN work_nodes n
    ON n.run_id = r.reporter_id
    OR n.id IN (SELECT node_id FROM work_node_runs WHERE run_id = CAST(r.reporter_id AS INTEGER))
  LEFT JOIN tree_jobs t ON t.root_node_id = n.id
 WHERE r.reporter_kind = 'run'
   AND COALESCE(n.tree_job_id, t.id) IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM task_approved_paths a WHERE a.task_id = r.task_id);
