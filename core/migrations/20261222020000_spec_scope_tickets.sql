-- `spec_scope_tickets`: the scope verification ticket a spec audit's verify is waiting on, as JSON
-- `{ticket,tree,trusted,started_ms}`. The audit submits once and polls this ticket on later passes, so
-- time queued behind other work never ends the audit or asks the owner. Cleared when verify answers.
-- `audited_head` and `content_sha` say what the ticket was submitted for (the audit worktree's commit
-- and the spec text); a pass auditing something else drops the row and submits afresh.
CREATE TABLE spec_scope_tickets (
    spec_id TEXT PRIMARY KEY REFERENCES specs(id) ON DELETE CASCADE,
    pending TEXT NOT NULL,
    audited_head TEXT NOT NULL DEFAULT '',
    content_sha TEXT NOT NULL DEFAULT ''
);
