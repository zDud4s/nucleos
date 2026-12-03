-- The paths the OWNER approved for one ticket (#483): the only record that lets a tree or resolver
-- run write a skill or agent file. Written by `POST /projects/{id}/tasks/{task}/approve-paths`
-- alone; `task_claims.hint_paths`/`guard_paths` are agent-written and never count.
CREATE TABLE task_approved_paths (
    task_id     INTEGER NOT NULL REFERENCES task_claims(id) ON DELETE CASCADE,
    path        TEXT    NOT NULL,
    approved_at TEXT    NOT NULL,
    PRIMARY KEY (task_id, path)
);
