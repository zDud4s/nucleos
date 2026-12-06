-- The sibling branches the OWNER approved a tree leaf to merge into its own worktree branch (#691):
-- the only record that lets `git merge tree/<job>/<other>` reach the VCS queue. Written by
-- `POST /projects/{id}/tasks/{task}/approve-merges` alone; ticket text, reports and agent-written
-- paths never count.
CREATE TABLE task_approved_merges (
    task_id     INTEGER NOT NULL REFERENCES task_claims(id) ON DELETE CASCADE,
    branch      TEXT    NOT NULL,
    approved_at TEXT    NOT NULL,
    PRIMARY KEY (task_id, branch)
);
