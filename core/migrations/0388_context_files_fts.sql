-- Lexical search over the project's state-dir files (plans, specs, loops, notes, handoffs).
-- Step 2, half A, of the local-model spec: mail (0058) and the feed (0057) already have an index of
-- this shape, run trajectories (0035) and web pages (0047) too; files were the one corpus with none.
--
-- Same mould as 0035/0057, line by line: external-content table, so the text stays in
-- `context_files` and the index holds only terms; `unicode61`; backfill in the migration; triggers
-- that keep the index honest.
--
-- `context_files` has a TEXT primary key, so it is a rowid table with an implicit `rowid` and not an
-- alias of a key, unlike `run_events.id` or `feed.id`. The index is addressed by that rowid. A rowid
-- is stable for the life of the row unless the table is VACUUMed without an INTEGER PRIMARY KEY; if
-- that is ever done, rebuild with `INSERT INTO context_files_fts(context_files_fts) VALUES('rebuild')`.
--
-- Both `rel_path` and `content` are indexed: a person looks for a file by its name as often as by
-- what it says.
CREATE VIRTUAL TABLE IF NOT EXISTS context_files_fts USING fts5(
    rel_path,
    content,
    content='context_files',
    content_rowid='rowid',
    tokenize='unicode61'
);

-- Backfill every version written before this migration.
-- (`rebuild` reads the content table: the same fill as an INSERT..SELECT, and DDL-only per G13.)
INSERT INTO context_files_fts(context_files_fts) VALUES('rebuild');

CREATE TRIGGER IF NOT EXISTS context_files_fts_insert AFTER INSERT ON context_files BEGIN
    INSERT INTO context_files_fts (rowid, rel_path, content)
    VALUES (new.rowid, new.rel_path, new.content);
END;

-- A version removed before it replicated (`DELETE ... WHERE central_seq IS NULL`) must leave the
-- index with it, or a search returns a rowid that points at nothing.
CREATE TRIGGER IF NOT EXISTS context_files_fts_delete AFTER DELETE ON context_files BEGIN
    INSERT INTO context_files_fts (context_files_fts, rowid, rel_path, content)
    VALUES ('delete', old.rowid, old.rel_path, old.content);
END;

-- Limited to the indexed columns: replication UPDATEs `central_seq`, `fork` and
-- `parent_version_id` on rows that never change text, and re-indexing a whole file for each is waste.
CREATE TRIGGER IF NOT EXISTS context_files_fts_update AFTER UPDATE OF rel_path, content ON context_files BEGIN
    INSERT INTO context_files_fts (context_files_fts, rowid, rel_path, content)
    VALUES ('delete', old.rowid, old.rel_path, old.content);
    INSERT INTO context_files_fts (rowid, rel_path, content)
    VALUES (new.rowid, new.rel_path, new.content);
END;
