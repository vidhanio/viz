-- Delegation keeps one record on the delegating side. A child is an ordinary
-- thread with a parent, launched and followed through the same requests a
-- client makes, so the receiver-side receipts, retraction tombstones, wake
-- ledger, continuation outbox and stopped-family ledger go.
CREATE TABLE tasks (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    -- No foreign key: a deleted parent's unfinished tasks stay until their
    -- children are told to stop.
    parent BLOB NOT NULL CHECK (length(parent) = 16),
    environment TEXT NOT NULL,
    request_id TEXT,
    title TEXT NOT NULL,
    -- The launch request, kept until the child exists.
    input TEXT,
    thread BLOB CHECK (length(thread) = 16),
    status TEXT NOT NULL
        CHECK (status IN ('pending', 'running', 'completed', 'failed', 'cancelled')),
    stop INTEGER NOT NULL DEFAULT 0 CHECK (stop IN (0, 1)),
    result TEXT,
    error TEXT,
    delivered INTEGER NOT NULL DEFAULT 0 CHECK (delivered IN (0, 1)),
    UNIQUE (parent, request_id)
) STRICT;
CREATE INDEX tasks_parent ON tasks(parent, seq);
CREATE INDEX tasks_undelivered ON tasks(seq) WHERE delivered = 0;

-- A settled task keeps its outcome. One still under way follows its child if
-- it has one, and otherwise fails, since its offer cannot be resumed.
INSERT INTO tasks
    (seq, id, parent, environment, request_id, title, thread, status, stop, result, error, delivered)
SELECT
    seq, id, parent, environment, request_id, title, thread,
    CASE
        WHEN phase = 'settled' THEN status
        WHEN thread IS NULL THEN 'failed'
        ELSE 'running'
    END,
    phase IN ('retracting', 'cancelling'),
    result,
    CASE
        WHEN phase <> 'settled' AND thread IS NULL THEN 'interrupted by an upgrade'
        ELSE error
    END,
    phase = 'settled' AND delivery = 'delivered'
FROM agent_tasks
WHERE parent IN (SELECT id FROM threads);

DROP TABLE agent_tasks;
DROP TABLE task_receipts;
DROP TABLE task_retractions;
DROP TABLE task_follow_ups;
DROP TABLE task_wakes;
DROP TABLE stopped_task_runs;

-- A run's kind says who queued it, which also orders the queue: user inputs
-- run before the server's resumes and task wakes. Steering lineage and
-- explicit queue positions existed only for task families and go.
CREATE TABLE new_runs (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('prompt', 'resume', 'wake', 'unprompted')),
    status TEXT NOT NULL
        CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    request_id TEXT,
    prompt TEXT NOT NULL,
    prompt_entry BLOB CHECK (length(prompt_entry) = 16),
    end_entry BLOB CHECK (length(end_entry) = 16),
    answer TEXT,
    error TEXT,
    usage TEXT,
    UNIQUE (thread, request_id)
) STRICT;
INSERT INTO new_runs
SELECT
    id, thread,
    CASE
        WHEN kind = 'unprompted' THEN 'unprompted'
        WHEN resume = 1 THEN 'resume'
        WHEN prompt_entry IS NOT NULL AND EXISTS (
            SELECT 1 FROM entries AS e
            WHERE e.id = runs.prompt_entry AND e.kind = 'task_result'
        ) THEN 'wake'
        ELSE 'prompt'
    END,
    status, request_id, prompt, prompt_entry, end_entry, answer, error, usage
FROM runs;
DROP TABLE runs;
ALTER TABLE new_runs RENAME TO runs;
CREATE INDEX runs_thread ON runs(thread, id DESC);
CREATE INDEX runs_queue ON runs(thread, id) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE UNIQUE INDEX runs_active ON runs(thread) WHERE status = 'running';

-- Whether a request waits is a column the server keeps, not a path into its
-- JSON state.
CREATE TABLE new_run_requests (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    run BLOB NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL,
    state TEXT NOT NULL,
    pending INTEGER NOT NULL CHECK (pending IN (0, 1))
) STRICT;
INSERT INTO new_run_requests
SELECT id, thread, run, created_at, body, state, json_extract(state, '$.type') = 'pending'
FROM run_requests;
DROP TABLE run_requests;
ALTER TABLE new_run_requests RENAME TO run_requests;
CREATE INDEX run_requests_pending ON run_requests(thread, id) WHERE pending = 1;
CREATE INDEX run_requests_run ON run_requests(run);

-- Every kind that starts a turn, as viz_protocol::starts_turn has it.
DROP INDEX entries_thread_turn_starts;
CREATE INDEX entries_thread_turn_starts ON entries(thread, id)
    WHERE kind IN ('prompt', 'continued', 'resumed', 'task_result');

CREATE INDEX threads_parent ON threads(parent) WHERE parent IS NOT NULL;
-- Importing a harness session looks its thread up by session id.
CREATE INDEX threads_session ON threads(json_extract(session, '$.session_id'));

-- Blob collection deletes unreferenced rows and then any file without a row,
-- so a staged blob whose reference rolled back needs no release record.
DROP TABLE blob_releases;
