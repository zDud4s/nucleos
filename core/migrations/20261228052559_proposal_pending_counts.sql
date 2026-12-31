-- The waiting-proposals term of the WIP brake (`open_proposals_term!`, core/src/wip.rs) counted
-- `proposals` rows, and pending `skipped-item` and `refused-action` rows are never decided, so its cost
-- grew with history. This keeps the pending rows counted per project and kind, maintained by triggers.
--
-- The project column is `scope_project`, not `project_id`: a row is deleted when its count reaches
-- zero, so forgetting a project (which deletes its proposals) leaves nothing here to forget.
-- A proposal with no project is never counted by the term, so it has no row.
CREATE TABLE IF NOT EXISTS proposal_pending_counts (
    scope_project TEXT NOT NULL,
    kind          TEXT NOT NULL,
    pending       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_project, kind)
) WITHOUT ROWID;

-- One row once the seed backfill filled the table from `proposals`. Until then readers count the rows.
CREATE TABLE IF NOT EXISTS proposal_pending_counts_seed (
    id        INTEGER PRIMARY KEY CHECK (id = 1),
    seeded_at TEXT NOT NULL
);

-- `ON CONFLICT ... DO NOTHING` then `UPDATE`, never `OR IGNORE`: an outer statement's OR clause
-- overrides the one written inside a trigger body.
CREATE TRIGGER IF NOT EXISTS proposal_pending_counts_ai
AFTER INSERT ON proposals
WHEN NEW.status = 'pending' AND NEW.project_id IS NOT NULL
BEGIN
    INSERT INTO proposal_pending_counts (scope_project, kind) VALUES (NEW.project_id, NEW.kind)
        ON CONFLICT (scope_project, kind) DO NOTHING;
    UPDATE proposal_pending_counts SET pending = pending + 1
        WHERE scope_project = NEW.project_id AND kind = NEW.kind;
END;

CREATE TRIGGER IF NOT EXISTS proposal_pending_counts_ad
AFTER DELETE ON proposals
WHEN OLD.status = 'pending' AND OLD.project_id IS NOT NULL
BEGIN
    UPDATE proposal_pending_counts SET pending = pending - 1
        WHERE scope_project = OLD.project_id AND kind = OLD.kind;
    DELETE FROM proposal_pending_counts
        WHERE scope_project = OLD.project_id AND kind = OLD.kind AND pending <= 0;
END;

-- An update takes the old row out and puts the new one in. The two halves are independent, so the
-- order SQLite fires them in does not matter.
CREATE TRIGGER IF NOT EXISTS proposal_pending_counts_au_old
AFTER UPDATE OF status, kind, project_id ON proposals
WHEN OLD.status = 'pending' AND OLD.project_id IS NOT NULL
BEGIN
    UPDATE proposal_pending_counts SET pending = pending - 1
        WHERE scope_project = OLD.project_id AND kind = OLD.kind;
    DELETE FROM proposal_pending_counts
        WHERE scope_project = OLD.project_id AND kind = OLD.kind AND pending <= 0;
END;

CREATE TRIGGER IF NOT EXISTS proposal_pending_counts_au_new
AFTER UPDATE OF status, kind, project_id ON proposals
WHEN NEW.status = 'pending' AND NEW.project_id IS NOT NULL
BEGIN
    INSERT INTO proposal_pending_counts (scope_project, kind) VALUES (NEW.project_id, NEW.kind)
        ON CONFLICT (scope_project, kind) DO NOTHING;
    UPDATE proposal_pending_counts SET pending = pending + 1
        WHERE scope_project = NEW.project_id AND kind = NEW.kind;
END;

-- `count_pending_team_actions` joins here by `proposal_id`; unindexed, every badge read walked every
-- action ever requested.
CREATE INDEX IF NOT EXISTS team_actions_by_proposal ON team_actions (proposal_id);
