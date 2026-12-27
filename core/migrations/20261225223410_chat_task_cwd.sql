-- The directory the turn that launched a chat task ran in, stored at launch: the conversation's own
-- may change later. NULL for rows older than this column, and for a turn that named no directory.
ALTER TABLE chat_tasks ADD COLUMN cwd TEXT;
