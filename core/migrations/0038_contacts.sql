ALTER TABLE emails ADD COLUMN direction TEXT NOT NULL DEFAULT 'inbound';
ALTER TABLE emails ADD COLUMN to_addrs  TEXT;
CREATE INDEX emails_by_from ON emails (from_addr);

CREATE TABLE contacts (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    display_name TEXT,
    created_at   TEXT NOT NULL
);

CREATE TABLE contact_addresses (
    address       TEXT PRIMARY KEY,
    contact_id    INTEGER NOT NULL REFERENCES contacts(id),
    first_seen    TEXT NOT NULL,
    last_seen     TEXT NOT NULL,
    messages_in   INTEGER NOT NULL DEFAULT 0,
    outbound_ever INTEGER NOT NULL DEFAULT 0,
    linked_by     TEXT NOT NULL DEFAULT 'implicit',
    linked_at     TEXT
);

CREATE TABLE contact_overrides (
    contact_id INTEGER PRIMARY KEY REFERENCES contacts(id),
    verdict    TEXT NOT NULL,
    note       TEXT,
    set_at     TEXT NOT NULL
);

CREATE TABLE contact_merge_rejections (
    lower_id    INTEGER NOT NULL,
    higher_id   INTEGER NOT NULL,
    rejected_at TEXT NOT NULL,
    PRIMARY KEY (lower_id, higher_id)
);

-- Backfill (spec §7): seed from the rows still inside the thirty-day window. Every row that exists
-- here is inbound (the default above is the definition), so nothing sets outbound_ever. Older mail
-- was already pruned and is not recoverable from the database. Each address gets its own implicit
-- person; the address is parked in display_name only to join on, and cleared right after.
INSERT INTO contacts (display_name, created_at)
SELECT lower(trim(from_addr)), MIN(received_at)
FROM emails
WHERE from_addr IS NOT NULL AND trim(from_addr) <> ''
GROUP BY lower(trim(from_addr));

INSERT INTO contact_addresses (
    address, contact_id, first_seen, last_seen, messages_in, outbound_ever, linked_by
)
SELECT lower(trim(e.from_addr)), c.id, MIN(e.received_at), MAX(e.received_at), COUNT(*), 0, 'implicit'
FROM emails e
JOIN contacts c ON c.display_name = lower(trim(e.from_addr))
WHERE e.from_addr IS NOT NULL AND trim(e.from_addr) <> ''
GROUP BY lower(trim(e.from_addr)), c.id;

UPDATE contacts SET display_name = NULL;
