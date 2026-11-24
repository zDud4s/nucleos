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
