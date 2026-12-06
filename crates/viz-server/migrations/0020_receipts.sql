-- A receipt survives deletion of its thread or run so a delayed request
-- cannot repeat the effect. The launch, send, and stop keys recorded before
-- receipts are dropped: they did not bind the request they answered, and a
-- client retrying across this upgrade is not worth a second matching rule.
CREATE TABLE receipts (
    namespace TEXT NOT NULL,
    operation TEXT NOT NULL CHECK (operation IN ('launch', 'send', 'stop')),
    key TEXT NOT NULL,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    response TEXT NOT NULL,
    PRIMARY KEY (namespace, operation, key)
) STRICT;

DROP TABLE stop_receipts;
DROP TABLE launch_requests;

ALTER TABLE cancelled_deliveries RENAME COLUMN principal TO namespace;

-- Remove the old send key and its inline UNIQUE constraint.
CREATE TABLE new_runs (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('prompt', 'resume', 'wake', 'unprompted')),
    status TEXT NOT NULL
        CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    prompt TEXT NOT NULL,
    prompt_entry BLOB CHECK (length(prompt_entry) = 16),
    end_entry BLOB CHECK (length(end_entry) = 16),
    answer TEXT,
    error TEXT,
    usage TEXT,
    failure_reason TEXT,
    failure_certainty TEXT,
    retry_at INTEGER,
    stop_requested_at INTEGER,
    late_outcome TEXT,
    quota_group TEXT
) STRICT;
INSERT INTO new_runs
SELECT id, thread, kind, status, prompt, prompt_entry, end_entry, answer, error, usage,
    failure_reason, failure_certainty, retry_at, stop_requested_at, late_outcome, quota_group
FROM runs;
DROP TABLE runs;
ALTER TABLE new_runs RENAME TO runs;

CREATE INDEX runs_thread ON runs(thread, id DESC);
CREATE INDEX runs_queue ON runs(thread, id) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE UNIQUE INDEX runs_active ON runs(thread) WHERE status = 'running';
CREATE INDEX runs_running_quota_group ON runs (quota_group) WHERE status = 'running';

CREATE TRIGGER changes_runs_insert AFTER INSERT ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;
CREATE TRIGGER changes_runs_update AFTER UPDATE ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;
CREATE TRIGGER changes_runs_delete AFTER DELETE ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.thread);
END;
