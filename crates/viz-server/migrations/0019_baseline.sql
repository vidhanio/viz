CREATE TABLE IF NOT EXISTS harness_catalogs (
    name TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    commands TEXT
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS checkpoint_releases (
    ref_id TEXT PRIMARY KEY,
    git_dir TEXT NOT NULL
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS project_access (
    project TEXT NOT NULL REFERENCES projects(path) ON DELETE CASCADE ON UPDATE CASCADE,
    harness TEXT NOT NULL,
    access TEXT NOT NULL,
    PRIMARY KEY (project, harness)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS harness_status (
    name TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    checked_at INTEGER NOT NULL
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS blobs (
    id TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    preview TEXT REFERENCES blobs(id) ON DELETE SET NULL,
    preview_mime TEXT
) STRICT;

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS blobs_preview ON blobs(preview) WHERE preview IS NOT NULL;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS blob_releases (
    id TEXT PRIMARY KEY
) WITHOUT ROWID;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS worktree_releases (
    path TEXT PRIMARY KEY,
    token TEXT NOT NULL
) WITHOUT ROWID;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS projects (
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    path TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    settings TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(settings)),
    icon_blob TEXT REFERENCES blobs(id) ON DELETE SET NULL,
    icon_mime TEXT,
    icon_fetched_at INTEGER,
    icon_mode TEXT
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS threads (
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
    settled_by TEXT CHECK (settled_by IN ('user', 'inactivity', 'pull_request')),
    kept INTEGER NOT NULL DEFAULT 0 CHECK (kept IN (0, 1)),
    snoozed_until INTEGER,
    auto_settle TEXT NOT NULL DEFAULT 'follow' CHECK (auto_settle IN ('follow', 'never')),
    last_input_at INTEGER,
    forked_from BLOB CHECK (length(forked_from) = 16),
    forked_at BLOB CHECK (length(forked_at) = 16),
    access TEXT
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS entries (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    tool_session TEXT,
    data TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 0
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS runs (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL DEFAULT 'prompt' CHECK (kind IN ('prompt', 'unprompted')),
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    position INTEGER NOT NULL,
    request_id TEXT,
    prompt TEXT NOT NULL,
    origin TEXT,
    prompt_entry BLOB CHECK (length(prompt_entry) = 16),
    end_entry BLOB CHECK (length(end_entry) = 16),
    answer TEXT,
    error TEXT,
    usage TEXT,
    UNIQUE (thread, request_id)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS run_requests (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    run BLOB NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL,
    state TEXT NOT NULL,
    pending INTEGER NOT NULL GENERATED ALWAYS AS (json_extract(state, '$.type') = 'pending') VIRTUAL
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS run_checkpoints (
    run BLOB PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    git_dir TEXT NOT NULL,
    before_ref TEXT NOT NULL,
    after_ref TEXT,
    common_dir TEXT
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS thread_attachments (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    blob TEXT NOT NULL REFERENCES blobs(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS thread_pulls (
    thread BLOB PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
    cwd TEXT NOT NULL,
    remote_host TEXT NOT NULL,
    remote_owner TEXT NOT NULL,
    remote_repo TEXT NOT NULL,
    pull_json TEXT NOT NULL,
    finished_at INTEGER
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS launch_requests (
    request_id TEXT PRIMARY KEY,
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB CHECK (length(run) = 16)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS fork_requests (
    request_id TEXT PRIMARY KEY NOT NULL,
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    prompt TEXT
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS task_receipts (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    PRIMARY KEY (environment, task)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS task_retractions (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    PRIMARY KEY (environment, task)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS task_follow_ups (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    text TEXT NOT NULL,
    PRIMARY KEY (environment, task, run)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS task_wakes (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    task BLOB NOT NULL CHECK (length(task) = 16),
    sequence BLOB NOT NULL CHECK (length(sequence) IN (0, 16)),
    run BLOB CHECK (length(run) = 16),
    PRIMARY KEY (thread, task, sequence)
) STRICT;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS agent_tasks (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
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

CREATE TABLE IF NOT EXISTS stopped_task_runs (
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    handled INTEGER NOT NULL CHECK (handled IN (0, 1)),
    PRIMARY KEY (thread, run)
) STRICT;

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS threads_project ON threads(project);

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS entries_thread ON entries(thread, id);

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS entries_tool ON entries(thread, tool_session, json_extract(data, '$.data.body.data.id'))
    WHERE tool_session IS NOT NULL;

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS entries_thread_visible
    ON entries(thread, id)
    WHERE json_extract(data, '$.kind') != 'tool_update';

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS entries_thread_turn_starts
    ON entries(thread, id)
    WHERE json_extract(data, '$.kind') IN ('prompt', 'continued');

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS runs_thread ON runs(thread, id DESC);

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS runs_queue ON runs(thread, position, id) WHERE status = 'queued';

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;

-- #[toasty::breakpoint]

CREATE UNIQUE INDEX IF NOT EXISTS runs_active ON runs(thread) WHERE status = 'running';

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS run_requests_pending ON run_requests(thread, id) WHERE pending;

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS run_requests_run ON run_requests(run);

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS thread_attachments_blob ON thread_attachments(blob);

-- #[toasty::breakpoint]

CREATE UNIQUE INDEX IF NOT EXISTS agent_tasks_request ON agent_tasks (parent, request_id) WHERE request_id IS NOT NULL;

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS agent_tasks_pending ON agent_tasks (id) WHERE delivery != 'delivered';

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS agent_tasks_family ON agent_tasks (parent, parent_run, wake_run);

-- #[toasty::breakpoint]

CREATE INDEX IF NOT EXISTS stopped_task_runs_pending ON stopped_task_runs (thread, run) WHERE handled = 0;

-- #[toasty::breakpoint]

CREATE VIRTUAL TABLE IF NOT EXISTS search_entries USING fts5(text);

-- #[toasty::breakpoint]

CREATE TRIGGER IF NOT EXISTS entry_search_delete AFTER DELETE ON entries BEGIN
    DELETE FROM search_entries WHERE rowid = old.rowid;
END;

-- #[toasty::breakpoint]

CREATE TABLE IF NOT EXISTS drafts (
    id BLOB PRIMARY KEY NOT NULL CHECK (length(id) = 16),
    thread BLOB UNIQUE REFERENCES threads(id) ON DELETE CASCADE,
    launch TEXT,
    prompt TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK ((thread IS NULL) <> (launch IS NULL))
) STRICT;

-- #[toasty::breakpoint]

PRAGMA user_version = 19;
