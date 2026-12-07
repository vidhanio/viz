-- The complete workspace schema. One migration file: single-user development
-- squashes rather than accreting incremental migrations.

CREATE TABLE harness_catalogs (
    name TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    commands TEXT,
    checked_at INTEGER,
    failed_at INTEGER
) STRICT;

CREATE TABLE projects (
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    path TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    settings TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(settings))
) STRICT;

CREATE TABLE threads (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    title TEXT NOT NULL,
    user_title INTEGER NOT NULL CHECK (user_title IN (0, 1)),
    harness TEXT NOT NULL,
    cwd TEXT NOT NULL,
    project TEXT REFERENCES projects(path) ON DELETE SET NULL,
    worktree TEXT,
    parent BLOB CHECK (length(parent) = 16),
    parent_environment TEXT,
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    unread INTEGER NOT NULL DEFAULT 0 CHECK (unread IN (0, 1)),
    updated_at INTEGER NOT NULL,
    session TEXT NOT NULL,
    model TEXT,
    thinking TEXT,
    settled_at INTEGER,
    last_input_at INTEGER,
    queue_held INTEGER NOT NULL DEFAULT 0 CHECK (queue_held IN (0, 1)),
    setup_failure TEXT,
    capacity_group TEXT,
    capacity_position INTEGER
) STRICT;

CREATE INDEX threads_project ON threads(project);
CREATE INDEX threads_parent ON threads(parent) WHERE parent IS NOT NULL;
CREATE INDEX threads_session ON threads(json_extract(session, '$.session_id'));
CREATE INDEX threads_capacity_group ON threads(capacity_group, capacity_position)
    WHERE capacity_group IS NOT NULL;

CREATE TABLE runs (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('prompt', 'resume', 'wake', 'unprompted')),
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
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
    quota_group TEXT,
    steers BLOB CHECK (length(steers) = 16),
    CHECK (
        (status IN ('queued', 'running') AND end_entry IS NULL AND error IS NULL)
        OR (status = 'completed' AND end_entry IS NOT NULL AND error IS NULL)
        OR (status = 'failed' AND error IS NOT NULL)
        OR status IN ('cancelled', 'interrupted')
    ),
    CHECK ((failure_reason IS NULL) = (failure_certainty IS NULL)),
    CHECK (retry_at IS NULL OR failure_reason IS NOT NULL)
) STRICT;

-- A thread runs one attempt at a time; the queue holds the rest.
CREATE UNIQUE INDEX runs_one_running_per_thread ON runs(thread) WHERE status = 'running';
CREATE INDEX runs_thread ON runs(thread, id DESC);
CREATE INDEX runs_queue ON runs(thread, id) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE INDEX runs_running_quota_group ON runs(quota_group) WHERE status = 'running';
CREATE INDEX runs_steers ON runs(steers) WHERE steers IS NOT NULL;

-- Work a thread has under way: running, or queued and not a user input held
-- by an interrupt.
CREATE VIEW pending_runs AS
    SELECT r.id, r.thread
    FROM runs AS r
    JOIN threads AS t ON t.id = r.thread
    WHERE r.status = 'running'
       OR (r.status = 'queued' AND NOT (r.kind = 'prompt' AND t.queue_held));

-- A run that ended never starts again; recovery and settlement only move a
-- run forward.
CREATE TRIGGER runs_terminal_is_final
BEFORE UPDATE OF status ON runs
WHEN old.status IN ('completed', 'failed', 'cancelled', 'interrupted')
 AND new.status IN ('queued', 'running')
BEGIN
    SELECT RAISE(ABORT, 'a terminal run cannot return to queued or running');
END;

CREATE TABLE run_requests (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    run BLOB NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL,
    state TEXT NOT NULL,
    pending INTEGER NOT NULL CHECK (pending IN (0, 1))
) STRICT;

CREATE INDEX run_requests_pending ON run_requests(thread, id) WHERE pending = 1;
CREATE INDEX run_requests_run ON run_requests(run);

CREATE TABLE entries (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    tool_session TEXT,
    data TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 0,
    kind TEXT NOT NULL DEFAULT '',
    tool_call TEXT,
    payload_blob TEXT REFERENCES blobs(id),
    payload_bytes INTEGER,
    CHECK ((payload_blob IS NULL) = (payload_bytes IS NULL)
       AND (payload_bytes IS NULL OR payload_bytes > 0))
) STRICT;

CREATE INDEX entries_thread ON entries(thread, id);
CREATE INDEX entries_tool ON entries(thread, tool_session, tool_call, id DESC)
    WHERE tool_session IS NOT NULL;
CREATE INDEX entries_thread_visible ON entries(thread, id) WHERE kind != 'tool_update';
CREATE INDEX entries_payload_blob ON entries(payload_blob) WHERE payload_blob IS NOT NULL;
CREATE INDEX entries_thread_turn_starts ON entries(thread, id)
    WHERE kind IN ('prompt', 'continued', 'resumed', 'task_result');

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
    revision INTEGER NOT NULL DEFAULT 1,
    CHECK ((thread IS NULL) <> (launch IS NULL))
) STRICT;

CREATE TABLE blobs (
    id TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE blob_stages (
    id TEXT PRIMARY KEY NOT NULL,
    blob TEXT,
    created_at INTEGER NOT NULL,
    principal TEXT,
    ready INTEGER NOT NULL DEFAULT 0
        CHECK (ready = 0 OR (ready = 1 AND blob IS NOT NULL AND principal IS NOT NULL))
) STRICT;

CREATE INDEX blob_stages_blob ON blob_stages(blob);
CREATE UNIQUE INDEX blob_stages_client ON blob_stages(blob, principal) WHERE ready = 1;

CREATE TABLE blob_collections (
    id TEXT PRIMARY KEY NOT NULL
) STRICT;

CREATE TABLE thread_attachments (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    blob TEXT NOT NULL REFERENCES blobs(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;

CREATE INDEX thread_attachments_blob ON thread_attachments(blob);

CREATE TABLE previews (
    source_blob TEXT REFERENCES blobs(id) ON DELETE CASCADE,
    source_file TEXT,
    revision INTEGER NOT NULL,
    max_px INTEGER NOT NULL,
    blob TEXT NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    CHECK ((source_blob IS NULL) <> (source_file IS NULL)),
    UNIQUE (source_blob, revision, max_px),
    UNIQUE (source_file, revision, max_px)
) STRICT;

CREATE INDEX previews_blob ON previews(blob);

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
    dispatched INTEGER NOT NULL DEFAULT 0 CHECK (dispatched IN (0, 1)),
    UNIQUE (parent, request_id)
) STRICT;

CREATE INDEX delegated_runs_child ON delegated_runs(child, seq);
CREATE INDEX delegated_runs_parent ON delegated_runs(parent, seq);

CREATE TABLE cancelled_deliveries (
    namespace TEXT NOT NULL,
    child BLOB NOT NULL CHECK (length(child) = 16),
    request_id TEXT NOT NULL,
    PRIMARY KEY (namespace, child, request_id)
) STRICT;

CREATE TABLE receipts (
    namespace TEXT NOT NULL,
    operation TEXT NOT NULL CHECK (operation IN ('launch', 'send', 'stop')),
    key TEXT NOT NULL,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    response TEXT NOT NULL,
    PRIMARY KEY (namespace, operation, key)
) STRICT;

CREATE TABLE checkouts (
    path TEXT PRIMARY KEY NOT NULL,
    is_git INTEGER NOT NULL CHECK (is_git IN (0, 1)),
    branch TEXT,
    CHECK (is_git OR branch IS NULL)
) STRICT;

CREATE TABLE worktree_removals (
    path TEXT PRIMARY KEY,
    token TEXT,
    force INTEGER NOT NULL DEFAULT 0 CHECK (force IN (0, 1))
) STRICT;

CREATE TABLE scratch_stages (
    path TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE VIEW checkout_paths AS
    SELECT path FROM projects
    UNION SELECT worktree FROM threads WHERE worktree IS NOT NULL;

-- The change journal is written by triggers in the same transaction as the
-- row it describes. `change_keys` accumulates what changed; the writer turns
-- it into typed payloads after the transaction and truncates it.
CREATE TABLE change_keys (
    kind TEXT NOT NULL,
    key ANY NOT NULL,
    PRIMARY KEY (kind, key)
) STRICT, WITHOUT ROWID;

CREATE TABLE change_links (environment TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread BLOB,
    payload TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    total_bytes INTEGER NOT NULL
) STRICT;

CREATE INDEX changes_scope ON changes(thread, seq);
CREATE INDEX changes_size ON changes(total_bytes);

CREATE TRIGGER changes_projects_insert AFTER INSERT ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('project', new.path);
END;
CREATE TRIGGER changes_projects_update AFTER UPDATE ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('project', new.path);
END;
CREATE TRIGGER changes_projects_delete AFTER DELETE ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('project', old.path);
END;

CREATE TRIGGER changes_threads_insert AFTER INSERT ON threads BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.id);
END;
CREATE TRIGGER changes_threads_update AFTER UPDATE ON threads BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.id);
END;
CREATE TRIGGER changes_threads_delete AFTER DELETE ON threads BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.id);
    INSERT OR IGNORE INTO change_keys SELECT 'child', child FROM delegated_runs WHERE parent = old.id;
END;

CREATE TRIGGER changes_drafts_insert AFTER INSERT ON drafts BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('draft', new.id);
END;
CREATE TRIGGER changes_drafts_update AFTER UPDATE ON drafts BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('draft', new.id);
END;
CREATE TRIGGER changes_drafts_delete AFTER DELETE ON drafts BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('draft', old.id);
END;

CREATE TRIGGER changes_delegated_runs_insert AFTER INSERT ON delegated_runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('child', new.child);
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.parent);
END;
CREATE TRIGGER changes_delegated_runs_update AFTER UPDATE ON delegated_runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('child', old.child);
    INSERT OR IGNORE INTO change_keys VALUES ('child', new.child);
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.parent);
END;
CREATE TRIGGER changes_delegated_runs_delete AFTER DELETE ON delegated_runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('child', old.child);
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.parent);
END;

CREATE TRIGGER changes_entries_insert AFTER INSERT ON entries WHEN new.kind <> 'tool_update' BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('entry', new.id);
END;
CREATE TRIGGER changes_entries_update AFTER UPDATE ON entries WHEN new.kind <> 'tool_update' BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('entry', new.id);
END;

CREATE TRIGGER changes_run_requests_insert AFTER INSERT ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;
CREATE TRIGGER changes_run_requests_update AFTER UPDATE ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;
CREATE TRIGGER changes_run_requests_delete AFTER DELETE ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.thread);
END;

CREATE TRIGGER changes_runs_insert AFTER INSERT ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;
CREATE TRIGGER changes_runs_update AFTER UPDATE ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;
CREATE TRIGGER changes_runs_delete AFTER DELETE ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.thread);
END;

CREATE TRIGGER changes_checkout_insert AFTER INSERT ON checkouts BEGIN
    INSERT OR IGNORE INTO change_keys SELECT 'project', path FROM projects WHERE path = new.path;
    INSERT OR IGNORE INTO change_keys SELECT 'thread', id FROM threads WHERE worktree = new.path;
END;
CREATE TRIGGER changes_checkout_update AFTER UPDATE ON checkouts BEGIN
    INSERT OR IGNORE INTO change_keys SELECT 'project', path FROM projects WHERE path = new.path;
    INSERT OR IGNORE INTO change_keys SELECT 'thread', id FROM threads WHERE worktree = new.path;
END;

CREATE TRIGGER checkout_paths_project_insert AFTER INSERT ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_project_delete AFTER DELETE ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_thread_insert AFTER INSERT ON threads WHEN new.worktree IS NOT NULL BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_thread_update AFTER UPDATE OF worktree ON threads
WHEN new.worktree IS NOT old.worktree BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_thread_delete AFTER DELETE ON threads WHEN old.worktree IS NOT NULL BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
