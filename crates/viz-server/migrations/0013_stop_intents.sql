-- Stop is a durable intent committed before settlement decides the outcome.
-- NULL means no stop was requested for this attempt.
ALTER TABLE runs ADD COLUMN stop_requested_at INTEGER;
-- The harness outcome that arrived after a winning stop, kept as evidence.
ALTER TABLE runs ADD COLUMN late_outcome TEXT;

-- A keyed stop returns the same receipt on retry. The receipt covers the exact
-- thread and scope, and its response records the run state after the commit.
CREATE TABLE stop_receipts (
    principal TEXT NOT NULL,
    request_id TEXT NOT NULL,
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    scope TEXT NOT NULL,
    response TEXT NOT NULL,
    PRIMARY KEY (principal, request_id)
) STRICT;
