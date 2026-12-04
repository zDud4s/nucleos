-- Probe tasks generated per principle (design D13, D15). Only adds.

-- calibrated_at NULL = not admitted. knowledge_id NULL = legacy shared task, never selected under
-- protocol v3. checks is a JSON array of {"kind", "spec"}; decision_question is a JSON object.
ALTER TABLE area_exam_tasks ADD COLUMN calibrated_at TEXT;
ALTER TABLE area_exam_tasks ADD COLUMN knowledge_id INTEGER;
ALTER TABLE area_exam_tasks ADD COLUMN principle_hash TEXT;
ALTER TABLE area_exam_tasks ADD COLUMN checks TEXT;
ALTER TABLE area_exam_tasks ADD COLUMN decision_question TEXT;
CREATE INDEX idx_area_exam_tasks_principle ON area_exam_tasks (knowledge_id, principle_hash);

-- status: generated | filtered_out | calibrating | ready | no_discriminating | superseded
-- (validated in Rust, so no constraint here).
CREATE TABLE area_exam_task_sets (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    knowledge_id INTEGER NOT NULL,
    principle_hash TEXT NOT NULL,
    status TEXT NOT NULL,
    notice_sent INTEGER NOT NULL DEFAULT 0,
    filter_net INTEGER,
    generator_runner TEXT,
    generator_model TEXT,
    protocol_version INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_area_exam_task_sets_principle
    ON area_exam_task_sets (knowledge_id, principle_hash);

CREATE TABLE area_exam_filter_answers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL,
    knowledge_id INTEGER NOT NULL,
    condition TEXT NOT NULL CHECK (condition IN ('with', 'without')),
    reply TEXT NOT NULL,
    letter TEXT,
    picks_principle INTEGER NOT NULL,
    runner TEXT,
    model TEXT,
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_area_exam_filter_answers_task
    ON area_exam_filter_answers (task_id, condition);
