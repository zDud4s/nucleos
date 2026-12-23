-- The tool calls a verify-wake continuation was refused (`verify_wakes.child_run_id`), one row per
-- refusal. The pre-tool hook writes a row when it refuses; the continuation's exit reads them to
-- tell whoever can act what was left undone. `refused-action` proposals keep one open row per run,
-- so they cannot carry the second refusal of a continuation. No foreign key, as in 0246.
CREATE TABLE verify_wake_refusals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    child_run_id INTEGER NOT NULL,
    tool_name TEXT NOT NULL,
    -- The tool input as `governance::shadow::stored_tool_input` stores it: redacted and capped.
    tool_input TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX verify_wake_refusals_child ON verify_wake_refusals (child_run_id);
