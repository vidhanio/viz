CREATE TABLE projects_new (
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
INSERT INTO projects_new (id, path, name, created_at, settings, icon_blob, icon_mime, icon_fetched_at, icon_mode)
SELECT (SELECT new FROM legacy_projects WHERE path = p.path), path, name, created_at, settings, icon_blob, icon_mime, icon_fetched_at, icon_mode
FROM projects AS p;

CREATE TABLE threads_new (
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
    pin INTEGER,
    sort_order INTEGER,
    auto_settle TEXT NOT NULL DEFAULT 'follow' CHECK (auto_settle IN ('follow', 'never')),
    last_input_at INTEGER,
    forked_from BLOB CHECK (length(forked_from) = 16),
    forked_at BLOB CHECK (length(forked_at) = 16),
    access TEXT
) STRICT;
INSERT INTO threads_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = t.id),
    title, user_title, harness, cwd, project, worktree,
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND old = t.parent AND scope =
        CASE WHEN t.parent_environment IS NULL OR t.parent_environment IN (SELECT name FROM legacy_local)
        THEN '' ELSE t.parent_environment END),
    parent_environment, archived, unread, updated_at, session, model, thinking, setup_failed,
    settled_at, settled_by, kept, snoozed_until, pin, sort_order, auto_settle, last_input_at,
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = t.forked_from),
    (SELECT new FROM legacy_ids WHERE kind = 'entry' AND scope = '' AND old = t.forked_at),
    access
FROM threads AS t ORDER BY t.id;

CREATE TABLE entries_new (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    tool_session TEXT,
    data TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO entries_new (seq, id, thread, tool_session, data, rev)
SELECT
    e.id,
    (SELECT new FROM legacy_ids WHERE kind = 'entry' AND scope = '' AND old = e.id),
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = e.thread),
    tool_session, data, rev
FROM entries AS e ORDER BY e.id;

CREATE TABLE runs_new (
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
INSERT INTO runs_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = r.id),
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = r.thread),
    kind, status, position, request_id, prompt, origin,
    (SELECT new FROM legacy_ids WHERE kind = 'entry' AND scope = '' AND old = r.prompt_entry),
    (SELECT new FROM legacy_ids WHERE kind = 'entry' AND scope = '' AND old = r.end_entry),
    answer, error, usage
FROM runs AS r ORDER BY r.id;

CREATE TABLE run_requests_new (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    run BLOB NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL,
    state TEXT NOT NULL,
    pending INTEGER NOT NULL GENERATED ALWAYS AS (json_extract(state, '$.type') = 'pending') VIRTUAL
) STRICT;
INSERT INTO run_requests_new (id, thread, run, created_at, body, state)
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'request' AND scope = '' AND old = q.id),
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = q.thread),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = q.run),
    created_at, body, state
FROM run_requests AS q ORDER BY q.id;

CREATE TABLE run_checkpoints_new (
    run BLOB PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    git_dir TEXT NOT NULL,
    before_ref TEXT NOT NULL,
    after_ref TEXT,
    common_dir TEXT
) STRICT;
INSERT INTO run_checkpoints_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = c.run),
    git_dir, before_ref, after_ref, common_dir
FROM run_checkpoints AS c;

CREATE TABLE thread_attachments_new (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    blob TEXT NOT NULL REFERENCES blobs(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;
INSERT INTO thread_attachments_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = a.thread),
    id, blob, name, mime
FROM thread_attachments AS a;

CREATE TABLE thread_pulls_new (
    thread BLOB PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
    cwd TEXT NOT NULL,
    remote_host TEXT NOT NULL,
    remote_owner TEXT NOT NULL,
    remote_repo TEXT NOT NULL,
    pull_json TEXT NOT NULL,
    finished_at INTEGER
) STRICT;
INSERT INTO thread_pulls_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = p.thread),
    cwd, remote_host, remote_owner, remote_repo, pull_json, finished_at
FROM thread_pulls AS p;

CREATE TABLE launch_requests_new (
    request_id TEXT PRIMARY KEY,
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB CHECK (length(run) = 16)
) STRICT;
INSERT INTO launch_requests_new
SELECT
    request_id,
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = l.thread),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = l.run)
FROM launch_requests AS l;

CREATE TABLE fork_requests_new (
    request_id TEXT PRIMARY KEY NOT NULL,
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    prompt TEXT
) STRICT;
INSERT INTO fork_requests_new
SELECT
    request_id,
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = f.thread),
    prompt
FROM fork_requests AS f;

CREATE TABLE task_receipts_new (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    PRIMARY KEY (environment, task)
) STRICT;
INSERT INTO task_receipts_new
SELECT
    environment,
    (SELECT new FROM legacy_tasks WHERE old = r.task),
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = r.thread),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = r.run)
FROM task_receipts AS r;

CREATE TABLE task_retractions_new (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    PRIMARY KEY (environment, task)
) STRICT;
INSERT INTO task_retractions_new
SELECT environment, (SELECT new FROM legacy_tasks WHERE old = r.task)
FROM task_retractions AS r;

CREATE TABLE task_follow_ups_new (
    environment TEXT NOT NULL,
    task BLOB NOT NULL CHECK (length(task) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    text TEXT NOT NULL,
    PRIMARY KEY (environment, task, run)
) STRICT;
INSERT INTO task_follow_ups_new
SELECT
    environment,
    (SELECT new FROM legacy_tasks WHERE old = f.task),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = f.run),
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = f.thread),
    text
FROM task_follow_ups AS f;

CREATE TABLE task_wakes_new (
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    task BLOB NOT NULL CHECK (length(task) = 16),
    sequence BLOB NOT NULL CHECK (length(sequence) IN (0, 16)),
    run BLOB CHECK (length(run) = 16),
    PRIMARY KEY (thread, task, sequence)
) STRICT;
INSERT INTO task_wakes_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = w.thread),
    (SELECT new FROM legacy_tasks WHERE old = w.task),
    CASE WHEN w.sequence = 0 THEN X'' ELSE
        (SELECT new FROM legacy_ids WHERE kind = 'run' AND old = w.sequence AND scope = coalesce(
            (SELECT CASE WHEN a.environment IN (SELECT name FROM legacy_local) THEN '' ELSE a.environment END
             FROM agent_tasks AS a WHERE a.id = w.task), ''))
    END,
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = w.run)
FROM task_wakes AS w;

CREATE TABLE agent_tasks_new (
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
INSERT INTO agent_tasks_new
SELECT
    (SELECT new FROM legacy_tasks WHERE old = a.id),
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = a.parent),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = a.parent_run),
    environment,
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND old = a.thread AND scope =
        CASE WHEN a.environment IN (SELECT name FROM legacy_local) THEN '' ELSE a.environment END),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND old = a.run AND scope =
        CASE WHEN a.environment IN (SELECT name FROM legacy_local) THEN '' ELSE a.environment END),
    status, title, result, error, payload, request_id, phase, delivery,
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = a.wake_run),
    dismissed
FROM agent_tasks AS a ORDER BY a.rowid;

CREATE TABLE stopped_task_runs_new (
    thread BLOB NOT NULL CHECK (length(thread) = 16),
    run BLOB NOT NULL CHECK (length(run) = 16),
    handled INTEGER NOT NULL CHECK (handled IN (0, 1)),
    PRIMARY KEY (thread, run)
) STRICT;
INSERT INTO stopped_task_runs_new
SELECT
    (SELECT new FROM legacy_ids WHERE kind = 'thread' AND scope = '' AND old = s.thread),
    (SELECT new FROM legacy_ids WHERE kind = 'run' AND scope = '' AND old = s.run),
    handled
FROM stopped_task_runs AS s;

CREATE TEMP TABLE legacy_search AS
SELECT s.rowid AS seq, s.text AS text FROM search_entries AS s
WHERE s.rowid IN (SELECT seq FROM entries_new);

DROP TABLE search_entries;
DROP TABLE stopped_task_runs;
DROP TABLE agent_tasks;
DROP TABLE task_wakes;
DROP TABLE task_follow_ups;
DROP TABLE task_retractions;
DROP TABLE task_receipts;
DROP TABLE fork_requests;
DROP TABLE launch_requests;
DROP TABLE thread_pulls;
DROP TABLE thread_attachments;
DROP TABLE run_checkpoints;
DROP TABLE run_requests;
DROP TABLE runs;
DROP TABLE entries;
DROP TABLE threads;
DROP TABLE projects;

ALTER TABLE projects_new RENAME TO projects;
ALTER TABLE threads_new RENAME TO threads;
ALTER TABLE entries_new RENAME TO entries;
ALTER TABLE runs_new RENAME TO runs;
ALTER TABLE run_requests_new RENAME TO run_requests;
ALTER TABLE run_checkpoints_new RENAME TO run_checkpoints;
ALTER TABLE thread_attachments_new RENAME TO thread_attachments;
ALTER TABLE thread_pulls_new RENAME TO thread_pulls;
ALTER TABLE launch_requests_new RENAME TO launch_requests;
ALTER TABLE fork_requests_new RENAME TO fork_requests;
ALTER TABLE task_receipts_new RENAME TO task_receipts;
ALTER TABLE task_retractions_new RENAME TO task_retractions;
ALTER TABLE task_follow_ups_new RENAME TO task_follow_ups;
ALTER TABLE task_wakes_new RENAME TO task_wakes;
ALTER TABLE agent_tasks_new RENAME TO agent_tasks;
ALTER TABLE stopped_task_runs_new RENAME TO stopped_task_runs;

CREATE INDEX threads_project ON threads(project);
CREATE INDEX entries_thread ON entries(thread, id);
CREATE INDEX entries_tool ON entries(thread, tool_session, json_extract(data, '$.data.body.data.id'))
    WHERE tool_session IS NOT NULL;
CREATE INDEX entries_thread_visible
    ON entries(thread, id)
    WHERE json_extract(data, '$.kind') != 'tool_update';
CREATE INDEX entries_thread_turn_starts
    ON entries(thread, id)
    WHERE json_extract(data, '$.kind') IN ('prompt', 'continued');
CREATE INDEX runs_thread ON runs(thread, id DESC);
CREATE INDEX runs_queue ON runs(thread, position, id) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE UNIQUE INDEX runs_active ON runs(thread) WHERE status = 'running';
CREATE INDEX run_requests_pending ON run_requests(thread, id) WHERE pending;
CREATE INDEX run_requests_run ON run_requests(run);
CREATE INDEX thread_attachments_blob ON thread_attachments(blob);
CREATE UNIQUE INDEX agent_tasks_request ON agent_tasks (parent, request_id) WHERE request_id IS NOT NULL;
CREATE INDEX agent_tasks_pending ON agent_tasks (id) WHERE delivery != 'delivered';
CREATE INDEX agent_tasks_family ON agent_tasks (parent, parent_run, wake_run);
CREATE INDEX stopped_task_runs_pending ON stopped_task_runs (thread, run) WHERE handled = 0;

CREATE VIRTUAL TABLE search_entries USING fts5(text);
INSERT INTO search_entries (rowid, text) SELECT seq, text FROM legacy_search;
CREATE TRIGGER entry_search_delete AFTER DELETE ON entries BEGIN
    DELETE FROM search_entries WHERE rowid = old.rowid;
END;

DROP TABLE temp.legacy_search;
DROP TABLE temp.legacy_ids;
DROP TABLE temp.legacy_tasks;
DROP TABLE temp.legacy_projects;
DROP TABLE temp.legacy_local;
