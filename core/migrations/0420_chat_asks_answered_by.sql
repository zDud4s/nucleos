-- Who answered a chat ask when a machine did ('judge', 'selector'); NULL means a person.
ALTER TABLE chat_asks ADD COLUMN answered_by TEXT;
