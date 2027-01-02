-- Shared lessons: the confirmed project lessons of the brain (`knowledge`) that travel between the
-- machines of a project, one row per share this machine published or received.
--
-- `share_id` is global (a `knowledge.id` is local and would collide). `rev` grows on every change
-- of the share, so a replay or an older state is a no-op. `state` is `active` or `withdrawn`.
-- `knowledge_id` is this machine's row for it: the lesson published, the copy received, or a row
-- that already said the same. The text is kept here so a withdrawal never needs the source row.
CREATE TABLE shared_lessons (
    share_id          TEXT PRIMARY KEY,
    project_id        TEXT NOT NULL,
    origin_machine_id TEXT NOT NULL,
    knowledge_id      INTEGER,
    rev               INTEGER NOT NULL,
    state             TEXT NOT NULL,
    layer             TEXT NOT NULL,
    kind              TEXT NOT NULL,
    title             TEXT NOT NULL,
    body              TEXT NOT NULL,
    fingerprint       TEXT,
    updated_at        TEXT NOT NULL
);

CREATE INDEX shared_lessons_by_knowledge ON shared_lessons (knowledge_id);
CREATE INDEX shared_lessons_by_origin ON shared_lessons (origin_machine_id, state);
