-- The trees a ticket is bound to (see task_claims/tree_binding.rs). An owner approval on a ticket
-- reaches the runs of these trees whoever holds the ticket, or nobody. Rows leave with the ticket,
-- or when the holder itself releases it.
--
-- The fill from the claims that already exist is a background backfill
-- (`tree_binding::register_backfill`): migrations carry DDL only.
CREATE TABLE task_claim_trees (
    task_id     INTEGER NOT NULL REFERENCES task_claims (id) ON DELETE CASCADE,
    tree_job_id TEXT    NOT NULL,
    bound_at    TEXT    NOT NULL,
    PRIMARY KEY (task_id, tree_job_id)
);
