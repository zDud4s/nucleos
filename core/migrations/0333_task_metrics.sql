-- Task metrics: one row per task of a project (a tree of work from the owner's request to its
-- integration), plus the owner's interventions classified by kind. They feed the four metrics that
-- judge a workflow change (spec 2026-11-08-workflow-auto-afinacao-design §6): time per task,
-- tokens/cost per task, memory within budget, owner interventions per task.
--
-- `size_class` is the comparability bucket, validated in Rust (`task_metrics::model`), like the
-- other closed vocabularies. `integrated_at` stays NULL until the task lands. `tokens` is the sum of
-- input, output and cache tokens of the tree's runs; `memory_in_budget` is NULL while unknown.
-- Timestamps are RFC 3339 text, the house convention. TEXT ids, no foreign keys.
CREATE TABLE task_metrics (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    root_id TEXT,
    source TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    size_class TEXT NOT NULL,
    requested_at TEXT NOT NULL,
    integrated_at TEXT,
    tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL NOT NULL DEFAULT 0,
    memory_in_budget INTEGER,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX task_metrics_project ON task_metrics (project_id, integrated_at);

-- `(task_id, source, source_ref)` is the idempotency key: ingesting the same prompt or turn twice
-- adds one row.
CREATE TABLE task_interventions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    at TEXT NOT NULL,
    source TEXT NOT NULL,
    source_ref TEXT NOT NULL,
    UNIQUE (task_id, source, source_ref)
);
