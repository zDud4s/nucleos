-- A maintained summary of the rollup half of `shadow::shadow_readiness`, so promotion readiness
-- stops re-reading every rollup row on each call (the shell polls the roster every 3 s).
--
-- It is NOT a window: the summary holds the whole kept history, folded per (project, action class).
-- `shadow_readiness` adds the LIVE `shadow_decisions` rows to it and answers exactly what the full
-- computation over the rollup tables answers (`shadow_readiness_full`, kept as the test reference).
--
-- DDL only. The triggers below keep the summary exact for ANY writer of the two rollup tables
-- (`rollup::prune` today). The rows already there are filled by the `shadow_readiness_summary_seed`
-- backfill (`backfill.rs`); until its marker row in `shadow_readiness_seed` exists, readers use the
-- full computation. Mode `shadow` only, like the readiness it feeds.
--
-- Counters of `shadow_decision_days` (sums, mode = 'shadow'): `day_rows` is how many rollup rows the
-- class has, so a class exists exactly when it has one (a summary row holding only kept reviewed
-- actions is not a class). `kept_reviewed` / `kept_disagreed` count `shadow_reviewed_actions`:
-- distinct hashes kept, and how many of them a person ever disagreed about.
CREATE TABLE IF NOT EXISTS shadow_readiness_summary (
    project_id TEXT NOT NULL,
    action_class TEXT NOT NULL,
    day_rows INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    withheld_total INTEGER NOT NULL DEFAULT 0,
    would_pend INTEGER NOT NULL DEFAULT 0,
    reviewed_pend INTEGER NOT NULL DEFAULT 0,
    kept_reviewed INTEGER NOT NULL DEFAULT 0,
    kept_disagreed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, action_class)
);

-- One row once the seed backfill has filled the summary (written in the same transaction).
CREATE TABLE IF NOT EXISTS shadow_readiness_seed (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    seeded_at TEXT NOT NULL
);

CREATE TRIGGER IF NOT EXISTS shadow_days_summary_ai
AFTER INSERT ON shadow_decision_days WHEN NEW.mode = 'shadow'
BEGIN
    INSERT INTO shadow_readiness_summary (project_id, action_class)
        VALUES (NEW.project_id, NEW.action_class)
        ON CONFLICT (project_id, action_class) DO NOTHING;
    UPDATE shadow_readiness_summary SET
        day_rows = day_rows + 1,
        total = total + NEW.total,
        withheld_total = withheld_total + NEW.would_pend + NEW.would_deny,
        would_pend = would_pend + NEW.would_pend,
        reviewed_pend = reviewed_pend + NEW.reviewed_pend
    WHERE project_id = NEW.project_id AND action_class = NEW.action_class;
END;

-- The row is created with `ON CONFLICT DO NOTHING`, not `INSERT OR IGNORE`: an OR clause on the statement
-- that fires a trigger overrides the one inside the trigger program (an upsert on the rollup table
-- would turn the IGNORE into ABORT and fail on the second row of a class). The deletes only UPDATE, so
-- a summary row removed by project exit is never recreated (negative) by a late delete.
--
-- An UPDATE is "take OLD out, put NEW in", as two triggers so each carries its own mode guard.
CREATE TRIGGER IF NOT EXISTS shadow_days_summary_au_old
AFTER UPDATE ON shadow_decision_days WHEN OLD.mode = 'shadow'
BEGIN
    UPDATE shadow_readiness_summary SET
        day_rows = day_rows - 1,
        total = total - OLD.total,
        withheld_total = withheld_total - OLD.would_pend - OLD.would_deny,
        would_pend = would_pend - OLD.would_pend,
        reviewed_pend = reviewed_pend - OLD.reviewed_pend
    WHERE project_id = OLD.project_id AND action_class = OLD.action_class;
END;

CREATE TRIGGER IF NOT EXISTS shadow_days_summary_au_new
AFTER UPDATE ON shadow_decision_days WHEN NEW.mode = 'shadow'
BEGIN
    INSERT INTO shadow_readiness_summary (project_id, action_class)
        VALUES (NEW.project_id, NEW.action_class)
        ON CONFLICT (project_id, action_class) DO NOTHING;
    UPDATE shadow_readiness_summary SET
        day_rows = day_rows + 1,
        total = total + NEW.total,
        withheld_total = withheld_total + NEW.would_pend + NEW.would_deny,
        would_pend = would_pend + NEW.would_pend,
        reviewed_pend = reviewed_pend + NEW.reviewed_pend
    WHERE project_id = NEW.project_id AND action_class = NEW.action_class;
END;

CREATE TRIGGER IF NOT EXISTS shadow_days_summary_ad
AFTER DELETE ON shadow_decision_days WHEN OLD.mode = 'shadow'
BEGIN
    UPDATE shadow_readiness_summary SET
        day_rows = day_rows - 1,
        total = total - OLD.total,
        withheld_total = withheld_total - OLD.would_pend - OLD.would_deny,
        would_pend = would_pend - OLD.would_pend,
        reviewed_pend = reviewed_pend - OLD.reviewed_pend
    WHERE project_id = OLD.project_id AND action_class = OLD.action_class;
END;

CREATE TRIGGER IF NOT EXISTS shadow_kept_summary_ai
AFTER INSERT ON shadow_reviewed_actions
BEGIN
    INSERT INTO shadow_readiness_summary (project_id, action_class)
        VALUES (NEW.project_id, NEW.action_class)
        ON CONFLICT (project_id, action_class) DO NOTHING;
    UPDATE shadow_readiness_summary SET
        kept_reviewed = kept_reviewed + 1,
        kept_disagreed = kept_disagreed + NEW.disagreed
    WHERE project_id = NEW.project_id AND action_class = NEW.action_class;
END;

CREATE TRIGGER IF NOT EXISTS shadow_kept_summary_au_old
AFTER UPDATE ON shadow_reviewed_actions
BEGIN
    UPDATE shadow_readiness_summary SET
        kept_reviewed = kept_reviewed - 1,
        kept_disagreed = kept_disagreed - OLD.disagreed
    WHERE project_id = OLD.project_id AND action_class = OLD.action_class;
END;

CREATE TRIGGER IF NOT EXISTS shadow_kept_summary_au_new
AFTER UPDATE ON shadow_reviewed_actions
BEGIN
    INSERT INTO shadow_readiness_summary (project_id, action_class)
        VALUES (NEW.project_id, NEW.action_class)
        ON CONFLICT (project_id, action_class) DO NOTHING;
    UPDATE shadow_readiness_summary SET
        kept_reviewed = kept_reviewed + 1,
        kept_disagreed = kept_disagreed + NEW.disagreed
    WHERE project_id = NEW.project_id AND action_class = NEW.action_class;
END;

CREATE TRIGGER IF NOT EXISTS shadow_kept_summary_ad
AFTER DELETE ON shadow_reviewed_actions
BEGIN
    UPDATE shadow_readiness_summary SET
        kept_reviewed = kept_reviewed - 1,
        kept_disagreed = kept_disagreed - OLD.disagreed
    WHERE project_id = OLD.project_id AND action_class = OLD.action_class;
END;

-- A revision counter for the project roster cache (`autopilot::roster::project_roster_cached`).
-- Triggers bump it on every change to what the roster reads, whatever writes it, so a cached roster
-- is never older than the last transition that touched it (the 15 s expiry is only a backstop).
-- No seed row: the first bump creates it, and a missing row reads as revision 0.
-- The `UPDATE OF` lists name only the columns the roster reads, so the hot run updates that touch
-- anything else (stdout, tokens, session ids) cost nothing here.
CREATE TABLE IF NOT EXISTS roster_rev (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    rev INTEGER NOT NULL
);

CREATE TRIGGER IF NOT EXISTS roster_rev_runs_ai AFTER INSERT ON runs
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_runs_au
AFTER UPDATE OF project_id, status, gate_status, completed_at, mode ON runs
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_runs_ad AFTER DELETE ON runs
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;

CREATE TRIGGER IF NOT EXISTS roster_rev_shadow_ai AFTER INSERT ON shadow_decisions
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_shadow_au
AFTER UPDATE OF human_verdict, run_id, decision ON shadow_decisions
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_shadow_ad AFTER DELETE ON shadow_decisions
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;

CREATE TRIGGER IF NOT EXISTS roster_rev_proposals_ai AFTER INSERT ON proposals
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_proposals_au
AFTER UPDATE OF status, kind, project_id ON proposals
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_proposals_ad AFTER DELETE ON proposals
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;

CREATE TRIGGER IF NOT EXISTS roster_rev_state_ai AFTER INSERT ON autopilot_state
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_state_au AFTER UPDATE ON autopilot_state
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_state_ad AFTER DELETE ON autopilot_state
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;

CREATE TRIGGER IF NOT EXISTS roster_rev_global_ai AFTER INSERT ON autopilot_global
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
CREATE TRIGGER IF NOT EXISTS roster_rev_global_au AFTER UPDATE ON autopilot_global
BEGIN
    INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1;
END;
