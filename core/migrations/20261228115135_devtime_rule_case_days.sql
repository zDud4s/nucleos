-- Maintained counters for `devtime::store::rule_case_counts`, so it stops joining the whole kept
-- history of `devtime_findings` with `devtime_feedback` on every call.
--
-- One row per (UTC day of the finding's `started_at`, rule). The reader sums the days after `since`'s
-- day and reads only `since`'s own day from the findings, so `since` answers exactly as before.
--
-- DDL only. The triggers keep the counters exact for any writer of the two tables. The rows already
-- there are filled by the `devtime_rule_case_days_seed` backfill (`backfill.rs`), one day per batch;
-- until it sets `seeded_at`, readers use the full computation.
CREATE TABLE IF NOT EXISTS devtime_rule_case_days (
    day TEXT NOT NULL,
    rule_id TEXT NOT NULL,
    total INTEGER NOT NULL DEFAULT 0,
    exact INTEGER NOT NULL DEFAULT 0,
    inferred_marked INTEGER NOT NULL DEFAULT 0,
    not_rework INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, rule_id)
) WITHOUT ROWID;

-- The seed's progress: `next_after` is the last day filled, `seeded_at` is set once all are.
CREATE TABLE IF NOT EXISTS devtime_rule_case_seed (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    next_after TEXT NOT NULL,
    seeded_at TEXT
);

-- The bounded read of one day, both by the reader (the partial day) and by the seed.
CREATE INDEX IF NOT EXISTS idx_devtime_findings_started
    ON devtime_findings (started_at, rule_id, confidence, finding_key);

-- `INSERT OR REPLACE` removes the old row without firing delete triggers (`recursive_triggers` is
-- off). The row about to be replaced is noted before the insert and taken out after it. A plain
-- insert or an upsert that ends up updating leaves the note behind; the next insert clears it.
CREATE TABLE IF NOT EXISTS devtime_rule_case_replaced_finding (
    finding_key TEXT PRIMARY KEY,
    day TEXT NOT NULL,
    rule_id TEXT NOT NULL,
    confidence TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS devtime_rule_case_replaced_mark (
    finding_key TEXT PRIMARY KEY,
    verdict TEXT NOT NULL
);

CREATE TRIGGER IF NOT EXISTS devtime_findings_cases_bi
BEFORE INSERT ON devtime_findings
BEGIN
    DELETE FROM devtime_rule_case_replaced_finding;
    INSERT INTO devtime_rule_case_replaced_finding (finding_key, day, rule_id, confidence)
        SELECT finding_key, substr(started_at, 1, 10), rule_id, confidence
        FROM devtime_findings WHERE finding_key = NEW.finding_key;
END;

-- The row is created with `ON CONFLICT DO NOTHING`, not `INSERT OR IGNORE`: an OR clause on the
-- statement that fires a trigger overrides the one inside the trigger program.
CREATE TRIGGER IF NOT EXISTS devtime_findings_cases_ai
AFTER INSERT ON devtime_findings
BEGIN
    UPDATE devtime_rule_case_days SET
        total = total - 1,
        exact = exact - (SELECT confidence = 'exact' FROM devtime_rule_case_replaced_finding
                         WHERE finding_key = NEW.finding_key),
        inferred_marked = inferred_marked
            - (SELECT confidence <> 'exact' FROM devtime_rule_case_replaced_finding
               WHERE finding_key = NEW.finding_key)
              * EXISTS (SELECT 1 FROM devtime_feedback WHERE finding_key = NEW.finding_key),
        not_rework = not_rework - EXISTS (SELECT 1 FROM devtime_feedback
            WHERE finding_key = NEW.finding_key AND verdict = 'not_rework')
    WHERE (day, rule_id) = (SELECT day, rule_id FROM devtime_rule_case_replaced_finding
                            WHERE finding_key = NEW.finding_key);
    INSERT INTO devtime_rule_case_days (day, rule_id)
        VALUES (substr(NEW.started_at, 1, 10), NEW.rule_id)
        ON CONFLICT (day, rule_id) DO NOTHING;
    UPDATE devtime_rule_case_days SET
        total = total + 1,
        exact = exact + (NEW.confidence = 'exact'),
        inferred_marked = inferred_marked + (NEW.confidence <> 'exact')
            * EXISTS (SELECT 1 FROM devtime_feedback WHERE finding_key = NEW.finding_key),
        not_rework = not_rework + EXISTS (SELECT 1 FROM devtime_feedback
            WHERE finding_key = NEW.finding_key AND verdict = 'not_rework')
    WHERE day = substr(NEW.started_at, 1, 10) AND rule_id = NEW.rule_id;
    DELETE FROM devtime_rule_case_days
    WHERE total = 0 AND (day, rule_id) = (SELECT day, rule_id FROM devtime_rule_case_replaced_finding
                                          WHERE finding_key = NEW.finding_key);
    DELETE FROM devtime_rule_case_replaced_finding;
END;

CREATE TRIGGER IF NOT EXISTS devtime_findings_cases_au
AFTER UPDATE OF finding_key, rule_id, confidence, started_at ON devtime_findings
WHEN OLD.finding_key IS NOT NEW.finding_key OR OLD.rule_id IS NOT NEW.rule_id
    OR OLD.confidence IS NOT NEW.confidence OR OLD.started_at IS NOT NEW.started_at
BEGIN
    UPDATE devtime_rule_case_days SET
        total = total - 1,
        exact = exact - (OLD.confidence = 'exact'),
        inferred_marked = inferred_marked - (OLD.confidence <> 'exact')
            * EXISTS (SELECT 1 FROM devtime_feedback WHERE finding_key = OLD.finding_key),
        not_rework = not_rework - EXISTS (SELECT 1 FROM devtime_feedback
            WHERE finding_key = OLD.finding_key AND verdict = 'not_rework')
    WHERE day = substr(OLD.started_at, 1, 10) AND rule_id = OLD.rule_id;
    INSERT INTO devtime_rule_case_days (day, rule_id)
        VALUES (substr(NEW.started_at, 1, 10), NEW.rule_id)
        ON CONFLICT (day, rule_id) DO NOTHING;
    UPDATE devtime_rule_case_days SET
        total = total + 1,
        exact = exact + (NEW.confidence = 'exact'),
        inferred_marked = inferred_marked + (NEW.confidence <> 'exact')
            * EXISTS (SELECT 1 FROM devtime_feedback WHERE finding_key = NEW.finding_key),
        not_rework = not_rework + EXISTS (SELECT 1 FROM devtime_feedback
            WHERE finding_key = NEW.finding_key AND verdict = 'not_rework')
    WHERE day = substr(NEW.started_at, 1, 10) AND rule_id = NEW.rule_id;
    DELETE FROM devtime_rule_case_days
    WHERE day = substr(OLD.started_at, 1, 10) AND rule_id = OLD.rule_id AND total = 0;
END;

CREATE TRIGGER IF NOT EXISTS devtime_findings_cases_ad
AFTER DELETE ON devtime_findings
BEGIN
    UPDATE devtime_rule_case_days SET
        total = total - 1,
        exact = exact - (OLD.confidence = 'exact'),
        inferred_marked = inferred_marked - (OLD.confidence <> 'exact')
            * EXISTS (SELECT 1 FROM devtime_feedback WHERE finding_key = OLD.finding_key),
        not_rework = not_rework - EXISTS (SELECT 1 FROM devtime_feedback
            WHERE finding_key = OLD.finding_key AND verdict = 'not_rework')
    WHERE day = substr(OLD.started_at, 1, 10) AND rule_id = OLD.rule_id;
    DELETE FROM devtime_rule_case_days
    WHERE day = substr(OLD.started_at, 1, 10) AND rule_id = OLD.rule_id AND total = 0;
    -- Only with `recursive_triggers` on: the replaced row was just taken out here, not twice.
    DELETE FROM devtime_rule_case_replaced_finding WHERE finding_key = OLD.finding_key;
END;

CREATE TRIGGER IF NOT EXISTS devtime_feedback_cases_bi
BEFORE INSERT ON devtime_feedback
BEGIN
    DELETE FROM devtime_rule_case_replaced_mark;
    INSERT INTO devtime_rule_case_replaced_mark (finding_key, verdict)
        SELECT finding_key, verdict FROM devtime_feedback WHERE finding_key = NEW.finding_key;
END;

-- A mark counts only while its finding exists, so each of these moves the finding's bucket, if any.
CREATE TRIGGER IF NOT EXISTS devtime_feedback_cases_ai
AFTER INSERT ON devtime_feedback
BEGIN
    UPDATE devtime_rule_case_days SET
        inferred_marked = inferred_marked - EXISTS (SELECT 1 FROM devtime_findings
                WHERE finding_key = NEW.finding_key AND confidence <> 'exact')
            * EXISTS (SELECT 1 FROM devtime_rule_case_replaced_mark
                      WHERE finding_key = NEW.finding_key),
        not_rework = not_rework - EXISTS (SELECT 1 FROM devtime_rule_case_replaced_mark
            WHERE finding_key = NEW.finding_key AND verdict = 'not_rework')
    WHERE (day, rule_id) = (SELECT substr(started_at, 1, 10), rule_id FROM devtime_findings
                            WHERE finding_key = NEW.finding_key);
    UPDATE devtime_rule_case_days SET
        inferred_marked = inferred_marked + EXISTS (SELECT 1 FROM devtime_findings
            WHERE finding_key = NEW.finding_key AND confidence <> 'exact'),
        not_rework = not_rework + (NEW.verdict = 'not_rework')
    WHERE (day, rule_id) = (SELECT substr(started_at, 1, 10), rule_id FROM devtime_findings
                            WHERE finding_key = NEW.finding_key);
    DELETE FROM devtime_rule_case_replaced_mark;
END;

CREATE TRIGGER IF NOT EXISTS devtime_feedback_cases_au
AFTER UPDATE OF finding_key, verdict ON devtime_feedback
WHEN OLD.finding_key IS NOT NEW.finding_key OR OLD.verdict IS NOT NEW.verdict
BEGIN
    UPDATE devtime_rule_case_days SET
        inferred_marked = inferred_marked - EXISTS (SELECT 1 FROM devtime_findings
            WHERE finding_key = OLD.finding_key AND confidence <> 'exact'),
        not_rework = not_rework - (OLD.verdict = 'not_rework')
    WHERE (day, rule_id) = (SELECT substr(started_at, 1, 10), rule_id FROM devtime_findings
                            WHERE finding_key = OLD.finding_key);
    UPDATE devtime_rule_case_days SET
        inferred_marked = inferred_marked + EXISTS (SELECT 1 FROM devtime_findings
            WHERE finding_key = NEW.finding_key AND confidence <> 'exact'),
        not_rework = not_rework + (NEW.verdict = 'not_rework')
    WHERE (day, rule_id) = (SELECT substr(started_at, 1, 10), rule_id FROM devtime_findings
                            WHERE finding_key = NEW.finding_key);
END;

CREATE TRIGGER IF NOT EXISTS devtime_feedback_cases_ad
AFTER DELETE ON devtime_feedback
BEGIN
    UPDATE devtime_rule_case_days SET
        inferred_marked = inferred_marked - EXISTS (SELECT 1 FROM devtime_findings
            WHERE finding_key = OLD.finding_key AND confidence <> 'exact'),
        not_rework = not_rework - (OLD.verdict = 'not_rework')
    WHERE (day, rule_id) = (SELECT substr(started_at, 1, 10), rule_id FROM devtime_findings
                            WHERE finding_key = OLD.finding_key);
    DELETE FROM devtime_rule_case_replaced_mark WHERE finding_key = OLD.finding_key;
END;
