-- The workspace schema as of Toasty migration 29, which every database
-- starts from. Databases created by Toasty adopt it in place (see db.rs).

CREATE TABLE harness_catalogs (
    name TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    commands TEXT
) STRICT;
CREATE TABLE harness_status (
    name TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    checked_at INTEGER NOT NULL
) STRICT;
CREATE TABLE blobs (
    id TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    preview TEXT REFERENCES blobs(id) ON DELETE SET NULL,
    preview_mime TEXT
) STRICT;
CREATE INDEX blobs_preview ON blobs(preview) WHERE preview IS NOT NULL;
CREATE TABLE blob_releases (
    id TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE worktree_releases (
    path TEXT PRIMARY KEY,
    token TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE projects (
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    path TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    settings TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(settings))) STRICT;
CREATE TABLE threads (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    title TEXT NOT NULL,
    user_title INTEGER NOT NULL,
    harness TEXT NOT NULL,
    cwd TEXT NOT NULL,
    project TEXT REFERENCES projects(path) ON DELETE SET NULL,
    worktree TEXT,
    parent BLOB CHECK (length(parent) = 16),
    parent_environment TEXT,
    archived INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    session TEXT NOT NULL,
    model TEXT,
    thinking TEXT,
    setup_failed INTEGER NOT NULL DEFAULT 0,
    settled_at INTEGER,
    last_input_at INTEGER) STRICT;
CREATE TABLE entries (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    tool_session TEXT,
    data TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 0
, kind TEXT NOT NULL DEFAULT '', tool_call TEXT, payload_blob TEXT REFERENCES blobs(id), payload_bytes INTEGER
    CHECK ((payload_blob IS NULL) = (payload_bytes IS NULL)
       AND (payload_bytes IS NULL OR payload_bytes > 0))) STRICT;
CREATE TABLE runs (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL DEFAULT 'prompt' CHECK (kind IN ('prompt', 'unprompted')),
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    position INTEGER NOT NULL,
    request_id TEXT,
    prompt TEXT NOT NULL,
    prompt_entry BLOB CHECK (length(prompt_entry) = 16),
    end_entry BLOB CHECK (length(end_entry) = 16),
    answer TEXT,
    error TEXT,
    usage TEXT, steered_from BLOB CHECK (length(steered_from) = 16), resume INTEGER NOT NULL DEFAULT 0 CHECK (resume IN (0, 1)),
    UNIQUE (thread, request_id)
) STRICT;
CREATE TABLE run_requests (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    run BLOB NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL,
    state TEXT NOT NULL,
    pending INTEGER NOT NULL GENERATED ALWAYS AS (json_extract(state, '$.type') = 'pending') VIRTUAL
) STRICT;
CREATE TABLE thread_attachments (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    blob TEXT NOT NULL REFERENCES blobs(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;
CREATE TABLE launch_requests (
    request_id TEXT PRIMARY KEY,
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB CHECK (length(run) = 16)
) STRICT;
CREATE TABLE task_receipts (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    PRIMARY KEY (environment, task)
) STRICT;
CREATE TABLE task_retractions (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    PRIMARY KEY (environment, task)
) STRICT;
CREATE TABLE task_follow_ups (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    text TEXT NOT NULL,
    PRIMARY KEY (environment, task, run)
) STRICT;
CREATE TABLE task_wakes (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    task BLOB NOT NULL CHECK (length(task) = 16),
    sequence BLOB NOT NULL CHECK (length(sequence) IN (0, 16)),
    run BLOB CHECK (length(run) = 16),
    PRIMARY KEY (thread, task, sequence)
) STRICT;
CREATE TABLE stopped_task_runs (
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    handled INTEGER NOT NULL CHECK (handled IN (0, 1)),
    PRIMARY KEY (thread, run)
) STRICT;
CREATE INDEX threads_project ON threads(project);
CREATE INDEX entries_thread ON entries(thread, id);
CREATE INDEX runs_thread ON runs(thread, id DESC);
CREATE INDEX runs_queue ON runs(thread, position, id) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE UNIQUE INDEX runs_active ON runs(thread) WHERE status = 'running';
CREATE INDEX run_requests_pending ON run_requests(thread, id) WHERE pending;
CREATE INDEX run_requests_run ON run_requests(run);
CREATE INDEX thread_attachments_blob ON thread_attachments(blob);
CREATE INDEX stopped_task_runs_pending ON stopped_task_runs (thread, run) WHERE handled = 0;
CREATE VIRTUAL TABLE search_entries USING fts5(text);
CREATE TRIGGER entry_search_delete AFTER DELETE ON entries BEGIN
    DELETE FROM search_entries WHERE rowid = old.rowid;
END;
CREATE TABLE drafts (
    id BLOB PRIMARY KEY NOT NULL CHECK (length(id) = 16),
    thread BLOB UNIQUE REFERENCES threads(id) ON DELETE CASCADE,
    launch TEXT,
    prompt TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK ((thread IS NULL) <> (launch IS NULL))
) STRICT;
CREATE INDEX entries_tool ON entries(thread, tool_session, tool_call, id DESC)
    WHERE tool_session IS NOT NULL;
CREATE INDEX entries_thread_visible ON entries(thread, id) WHERE kind != 'tool_update';
CREATE INDEX entries_thread_turn_starts ON entries(thread, id) WHERE kind IN ('prompt', 'continued');
CREATE INDEX entries_payload_blob ON entries(payload_blob) WHERE payload_blob IS NOT NULL;
CREATE TABLE "agent_tasks" (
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
CREATE UNIQUE INDEX agent_tasks_request ON agent_tasks (parent, request_id) WHERE request_id IS NOT NULL;
CREATE INDEX agent_tasks_pending ON agent_tasks (id) WHERE delivery != 'delivered';
CREATE INDEX agent_tasks_family ON agent_tasks (parent, parent_run, wake_run);
CREATE INDEX runs_steered ON runs(thread, steered_from) WHERE steered_from IS NOT NULL;
CREATE INDEX task_wakes_run ON task_wakes(thread, run) WHERE run IS NOT NULL;
