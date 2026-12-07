-- The complete workspace schema. One migration file: single-user development
-- squashes rather than accreting incremental migrations.

CREATE TABLE projects (
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    path TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL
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
    setup_failure TEXT
) STRICT;

CREATE INDEX threads_project ON threads(project);
CREATE INDEX threads_parent ON threads(parent) WHERE parent IS NOT NULL;
-- One thread per harness session.
CREATE UNIQUE INDEX threads_session ON threads(harness, json_extract(session, '$.session_id'))
    WHERE json_extract(session, '$.session_id') IS NOT NULL;

CREATE TABLE runs (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('prompt', 'resume', 'unprompted')),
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
    steers BLOB CHECK (length(steers) = 16),
    CHECK (
        (status IN ('queued', 'running') AND end_entry IS NULL AND error IS NULL)
        OR (status = 'completed' AND end_entry IS NOT NULL AND error IS NULL)
        OR (status = 'failed' AND error IS NOT NULL)
        OR status IN ('cancelled', 'interrupted')
    ),
    CHECK ((failure_reason IS NULL) = (failure_certainty IS NULL)),
    CHECK (retry_at IS NULL OR failure_reason IS NOT NULL),
    UNIQUE (id, thread)
) STRICT;

-- A thread runs one attempt at a time and holds at most one pending user input.
CREATE UNIQUE INDEX runs_one_running_per_thread ON runs(thread) WHERE status = 'running';
CREATE UNIQUE INDEX runs_one_pending_user_input ON runs(thread) WHERE status = 'queued' AND kind = 'prompt';
CREATE INDEX runs_thread ON runs(thread, id DESC);
CREATE INDEX runs_queue ON runs(thread, id) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE INDEX runs_steers ON runs(steers) WHERE steers IS NOT NULL;

-- A run that ended keeps how it ended; recovery and settlement only move a
-- run forward, and the first settlement wins.
CREATE TRIGGER runs_terminal_is_final
BEFORE UPDATE OF status ON runs
WHEN old.status IN ('completed', 'failed', 'cancelled', 'interrupted')
 AND new.status <> old.status
BEGIN
    SELECT RAISE(ABORT, 'a terminal run keeps its status');
END;

-- A request belongs to a run of its own thread.
CREATE TABLE run_requests (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL,
    run BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL,
    state TEXT NOT NULL,
    pending INTEGER NOT NULL CHECK (pending IN (0, 1)),
    FOREIGN KEY (run, thread) REFERENCES runs(id, thread) ON DELETE CASCADE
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
    revision INTEGER NOT NULL,
    CHECK ((thread IS NULL) <> (launch IS NULL)),
    -- A thread's draft is addressed by the thread's own UUID.
    CHECK (thread IS NULL OR id = thread)
) STRICT;

-- Every draft save takes the next value, so a revision is never reused, even
-- by a draft deleted and created again: a write expecting an old revision
-- cannot match a recreated draft.
CREATE TABLE draft_revisions (last INTEGER NOT NULL) STRICT;
INSERT INTO draft_revisions (last) VALUES (0);

CREATE TABLE blobs (
    id TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

-- One keyed launch or send to `thread`, decided once: accepted (with the
-- digest of what it asked for and what it produced) or cancelled before any
-- delivery under its key was accepted. The first commit for a key wins, so a
-- retry replays the accepted result and a cancelled key is never accepted.
-- Deleting a thread forgets its deliveries.
CREATE TABLE deliveries (
    namespace TEXT NOT NULL,
    key TEXT NOT NULL,
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    state TEXT NOT NULL CHECK (state IN ('accepted', 'cancelled')),
    digest BLOB CHECK (length(digest) = 32),
    run BLOB CHECK (length(run) = 16),
    PRIMARY KEY (namespace, key),
    CHECK ((state = 'accepted') = (digest IS NOT NULL)),
    CHECK (state = 'accepted' OR run IS NULL)
) STRICT;

CREATE INDEX deliveries_thread ON deliveries(thread);

CREATE TRIGGER deliveries_decided_once
BEFORE UPDATE ON deliveries
BEGIN
    SELECT RAISE(ABORT, 'a delivery is decided once');
END;

CREATE TRIGGER deliveries_forget_deleted_threads AFTER DELETE ON threads BEGIN
    DELETE FROM deliveries WHERE thread = old.id;
END;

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
    dispatched INTEGER NOT NULL DEFAULT 0 CHECK (dispatched IN (0, 1)),
    UNIQUE (parent, request_id)
) STRICT;

CREATE INDEX delegated_runs_child ON delegated_runs(child, seq);
CREATE INDEX delegated_runs_parent ON delegated_runs(parent, seq);

CREATE TABLE checkouts (
    path TEXT PRIMARY KEY NOT NULL,
    is_git INTEGER NOT NULL CHECK (is_git IN (0, 1)),
    branch TEXT,
    CHECK (is_git OR branch IS NULL)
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
