-- A queued delivery can have committed on its owner even without an acknowledgment.
ALTER TABLE delegated_runs ADD COLUMN dispatched INTEGER NOT NULL DEFAULT 0
    CHECK (dispatched IN (0, 1));
UPDATE delegated_runs SET dispatched = 1 WHERE status = 'pending';

-- Owner-side fences prevent a delayed launch or send from committing after cancellation.
CREATE TABLE cancelled_deliveries (
    principal TEXT NOT NULL,
    child BLOB NOT NULL CHECK (length(child) = 16),
    request_id TEXT NOT NULL,
    PRIMARY KEY (principal, child, request_id)
) STRICT;
