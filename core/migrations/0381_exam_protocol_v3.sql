-- Exam protocol v3 (design D13, D14, D15). Only adds: older rows keep their values and stay
-- readable, they just no longer satisfy the validity predicate.

ALTER TABLE area_exam_results ADD COLUMN pair_seq INTEGER;
ALTER TABLE area_exam_results ADD COLUMN pair_order TEXT;
ALTER TABLE area_exam_results ADD COLUMN arm_pos INTEGER;
ALTER TABLE area_exam_results ADD COLUMN seed INTEGER;
ALTER TABLE area_exam_results ADD COLUMN context_hash TEXT;
ALTER TABLE area_exam_results ADD COLUMN kind TEXT;
-- Graded score: `score` stays and equals checks_passed / checks_total.
ALTER TABLE area_exam_results ADD COLUMN checks_passed INTEGER;
ALTER TABLE area_exam_results ADD COLUMN checks_total INTEGER;

-- The WHERE is `valid_result_sql!()` verbatim (the literal 3 is EXAM_PROTOCOL_VERSION); a test reads
-- this file and keeps them equal. Same index name as before, now keyed by the pair.
DROP INDEX idx_area_exam_results_valid;
CREATE UNIQUE INDEX idx_area_exam_results_valid
    ON area_exam_results (knowledge_id, pair_seq, arm_pos)
    WHERE invalidated_at IS NULL AND protocol_version >= 3 AND subject_agent_id IS NOT NULL AND principle_knowledge_id IS NOT NULL AND runner IS NOT NULL AND model IS NOT NULL AND prompt_hash IS NOT NULL AND pair_seq IS NOT NULL AND pair_order IS NOT NULL AND arm_pos IN (1, 2) AND seed IS NOT NULL AND context_hash IS NOT NULL AND ((condition = 'with' AND principle_hash IS NOT NULL) OR (condition = 'without' AND principle_hash IS NULL));

DROP TRIGGER trg_area_exam_results_v2_insert;
DROP TRIGGER trg_area_exam_results_v2_update;

CREATE TRIGGER trg_area_exam_results_v3_insert
BEFORE INSERT ON area_exam_results
WHEN NEW.invalidated_at IS NULL AND NEW.protocol_version >= 3
     AND (NEW.invalidated_at IS NULL AND NEW.protocol_version >= 3 AND NEW.subject_agent_id IS NOT NULL AND NEW.principle_knowledge_id IS NOT NULL AND NEW.runner IS NOT NULL AND NEW.model IS NOT NULL AND NEW.prompt_hash IS NOT NULL AND NEW.pair_seq IS NOT NULL AND NEW.pair_order IS NOT NULL AND NEW.arm_pos IN (1, 2) AND NEW.seed IS NOT NULL AND NEW.context_hash IS NOT NULL AND ((NEW.condition = 'with' AND NEW.principle_hash IS NOT NULL) OR (NEW.condition = 'without' AND NEW.principle_hash IS NULL))) IS NOT 1
BEGIN
  SELECT RAISE(ABORT, 'exam result v3 requires the launch audit and the pair columns (pair_seq, pair_order, arm_pos, seed, context_hash)');
END;

CREATE TRIGGER trg_area_exam_results_v3_update
BEFORE UPDATE ON area_exam_results
WHEN NEW.invalidated_at IS NULL AND NEW.protocol_version >= 3
     AND (NEW.invalidated_at IS NULL AND NEW.protocol_version >= 3 AND NEW.subject_agent_id IS NOT NULL AND NEW.principle_knowledge_id IS NOT NULL AND NEW.runner IS NOT NULL AND NEW.model IS NOT NULL AND NEW.prompt_hash IS NOT NULL AND NEW.pair_seq IS NOT NULL AND NEW.pair_order IS NOT NULL AND NEW.arm_pos IN (1, 2) AND NEW.seed IS NOT NULL AND NEW.context_hash IS NOT NULL AND ((NEW.condition = 'with' AND NEW.principle_hash IS NOT NULL) OR (NEW.condition = 'without' AND NEW.principle_hash IS NULL))) IS NOT 1
BEGIN
  SELECT RAISE(ABORT, 'exam result v3 requires the launch audit and the pair columns (pair_seq, pair_order, arm_pos, seed, context_hash)');
END;

CREATE TABLE area_exam_calibration_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL,
    score REAL NOT NULL,
    checks_passed INTEGER,
    checks_total INTEGER,
    run_id INTEGER,
    protocol_version INTEGER NOT NULL,
    runner TEXT,
    model TEXT,
    prompt_hash TEXT,
    context_hash TEXT,
    invalidated_at TEXT,
    invalidated_reason TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX idx_area_exam_calibration_runs_task ON area_exam_calibration_runs (task_id);

CREATE TABLE area_exam_infra_failures (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    area TEXT NOT NULL,
    knowledge_id INTEGER NOT NULL,
    task_id INTEGER NOT NULL,
    condition TEXT NOT NULL,
    reason TEXT NOT NULL,
    protocol_version INTEGER NOT NULL,
    runner TEXT,
    model TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX idx_area_exam_infra_failures_area
    ON area_exam_infra_failures (area, protocol_version);

-- arm_pos is the arm label (1 = arm A, 2 = arm B); run_order says which of the two ran first.
CREATE TABLE area_exam_aa_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    area TEXT NOT NULL,
    pair_seq INTEGER NOT NULL,
    arm_pos INTEGER NOT NULL CHECK (arm_pos IN (1, 2)),
    run_order INTEGER NOT NULL CHECK (run_order IN (1, 2)),
    seed INTEGER NOT NULL,
    task_id INTEGER NOT NULL,
    kind TEXT,
    score REAL NOT NULL,
    checks_passed INTEGER,
    checks_total INTEGER,
    runner TEXT NOT NULL,
    model TEXT NOT NULL,
    prompt_hash TEXT NOT NULL,
    context_hash TEXT NOT NULL,
    run_id INTEGER,
    protocol_version INTEGER NOT NULL,
    invalidated_at TEXT,
    invalidated_reason TEXT,
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_area_exam_aa_runs_pair
    ON area_exam_aa_runs (area, pair_seq, arm_pos)
    WHERE invalidated_at IS NULL;

CREATE TABLE area_exam_aa_checks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    area TEXT NOT NULL,
    protocol_version INTEGER NOT NULL,
    runner TEXT NOT NULL,
    model TEXT NOT NULL,
    discordant INTEGER NOT NULL,
    first_wins INTEGER NOT NULL,
    ties INTEGER NOT NULL,
    p_value REAL,
    verdict TEXT NOT NULL,
    decision_id TEXT,
    checked_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);

-- first_arm_wins / discordant report the order effect; applied = 1 when the verdict acted.
CREATE TABLE area_exam_verdicts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    knowledge_id INTEGER NOT NULL,
    decision TEXT NOT NULL,
    wins INTEGER NOT NULL,
    losses INTEGER NOT NULL,
    ties INTEGER NOT NULL,
    by_kind TEXT NOT NULL,
    statistic REAL NOT NULL,
    first_arm_wins INTEGER NOT NULL DEFAULT 0,
    discordant INTEGER NOT NULL DEFAULT 0,
    tie_rate REAL NOT NULL DEFAULT 0,
    tie_notice_sent INTEGER NOT NULL DEFAULT 0,
    applied INTEGER NOT NULL DEFAULT 0,
    protocol_version INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
