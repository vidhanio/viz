-- The origin keeps delivery receipts and cached outcomes for child threads.
-- Keep the old request IDs for launches that may already have reached a peer.
CREATE TABLE delegated_runs (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    parent BLOB NOT NULL CHECK (length(parent) = 16),
    environment TEXT NOT NULL,
    request_id TEXT,
    title TEXT NOT NULL,
    input TEXT,
    child BLOB NOT NULL CHECK (length(child) = 16),
    run BLOB CHECK (length(run) = 16),
    started INTEGER NOT NULL DEFAULT 0 CHECK (started IN (0, 1)),
    status TEXT NOT NULL
        CHECK (status IN ('pending', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    stop INTEGER NOT NULL DEFAULT 0 CHECK (stop IN (0, 1)),
    result TEXT,
    error TEXT,
    legacy INTEGER NOT NULL DEFAULT 0 CHECK (legacy IN (0, 1)),
    UNIQUE (parent, request_id)
) STRICT;

INSERT INTO delegated_runs
    (seq, id, parent, environment, request_id, title, input, child, started,
     status, stop, result, error, legacy)
SELECT seq, id, parent, environment, request_id, title, input,
       COALESCE(thread, unhex(substr(json_extract(input, '$.thread'), 5), '-'), id),
       thread IS NOT NULL OR json_extract(input, '$.thread') IS NOT NULL,
       status, stop, result, error, 1
FROM tasks;

CREATE INDEX delegated_runs_child ON delegated_runs(child, seq);
CREATE INDEX delegated_runs_parent ON delegated_runs(parent, seq);
DROP TABLE tasks;
