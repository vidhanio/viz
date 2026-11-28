CREATE TABLE agent_tasks_with_sequence (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    parent BLOB NOT NULL CHECK (length(parent) = 16),
    parent_run BLOB CHECK (length(parent_run) = 16),
    environment TEXT NOT NULL,
    thread BLOB CHECK (length(thread) = 16),
    run BLOB CHECK (length(run) = 16),
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled')),
    title TEXT NOT NULL,
    result TEXT,
    error TEXT,
    payload TEXT,
    request_id TEXT,
    phase TEXT NOT NULL CHECK (phase IN ('pending', 'offered', 'retracting', 'accepted', 'cancelling', 'settled')),
    delivery TEXT NOT NULL CHECK (delivery IN ('prompt', 'entry_only', 'delivered')),
    wake_run BLOB CHECK (length(wake_run) = 16),
    dismissed INTEGER NOT NULL DEFAULT 0 CHECK (dismissed IN (0, 1)),
    CHECK ((thread IS NULL) = (run IS NULL))
) STRICT;

-- #[toasty::breakpoint]

INSERT INTO agent_tasks_with_sequence (
    seq, id, parent, parent_run, environment, thread, run, status, title, result,
    error, payload, request_id, phase, delivery, wake_run, dismissed
)
SELECT rowid, id, parent, parent_run, environment, thread, run, status, title, result,
       error, payload, request_id, phase, delivery, wake_run, dismissed
FROM agent_tasks;

-- #[toasty::breakpoint]

DROP TABLE agent_tasks;

-- #[toasty::breakpoint]

ALTER TABLE agent_tasks_with_sequence RENAME TO agent_tasks;

-- #[toasty::breakpoint]

CREATE UNIQUE INDEX agent_tasks_request ON agent_tasks (parent, request_id) WHERE request_id IS NOT NULL;

-- #[toasty::breakpoint]

CREATE INDEX agent_tasks_pending ON agent_tasks (id) WHERE delivery != 'delivered';

-- #[toasty::breakpoint]

CREATE INDEX agent_tasks_family ON agent_tasks (parent, parent_run, wake_run);
