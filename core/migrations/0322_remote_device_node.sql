-- Central and nodes, phase 1: a node daemon pairs with its central like a browser does, but the
-- device it becomes is of kind 'node' and reaches only the node routes. `machine_id` binds the
-- device to the one machine that joined with it (set once by POST /central/hello).

ALTER TABLE remote_devices ADD COLUMN kind TEXT NOT NULL DEFAULT 'browser';
ALTER TABLE remote_devices ADD COLUMN machine_id TEXT;
ALTER TABLE pairing_codes ADD COLUMN kind TEXT NOT NULL DEFAULT 'browser';
