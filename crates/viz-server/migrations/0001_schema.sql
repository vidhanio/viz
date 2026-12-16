CREATE TABLE projects (
    path       TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE threads (
    id           TEXT PRIMARY KEY,
    title        TEXT NOT NULL DEFAULT '',       -- auto-title fills only ''
    project      TEXT REFERENCES projects(path) ON DELETE SET NULL,
    cwd          TEXT NOT NULL,
    worktree     TEXT UNIQUE,                    -- managed worktree under $STATE/worktrees/
    harness      TEXT,
    model        TEXT,
    options_json TEXT NOT NULL DEFAULT '{}',     -- desired session options
    session_id   TEXT,                           -- native ACP session to resume; NULL -> fresh + seed
    parent_env   TEXT,
    parent_id    TEXT,
    bot          TEXT UNIQUE,                    -- non-null iff this is a bot home thread
    archived     INTEGER NOT NULL DEFAULT 0,
    unread       INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;
CREATE INDEX threads_project ON threads(project);

-- Real LLM turns only (no configure/switch/open/repo/flush/unprompted rows).
CREATE TABLE turns (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    thread_id   TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    status      TEXT NOT NULL CHECK (status IN
                    ('queued','running','completed','failed','cancelled','interrupted')),
    prompt_json TEXT NOT NULL,                   -- { text, attachments: [digest] }
    origin      TEXT NOT NULL DEFAULT 'user',    -- user | agent | discord | timer
    reply_to    TEXT,                            -- Discord channel id if replying to a DM
    error       TEXT,
    usage_json  TEXT,
    created_at  INTEGER NOT NULL,
    ended_at    INTEGER
) STRICT;
CREATE UNIQUE INDEX turns_one_running ON turns(thread_id) WHERE status = 'running';
CREATE INDEX turns_queue ON turns(thread_id, seq) WHERE status = 'queued';
CREATE INDEX turns_thread ON turns(thread_id, seq);

-- Unified transcript. Tool calls UPDATE in place by `id`; huge tool outputs truncated once on ingest.
CREATE TABLE entries (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    id         TEXT NOT NULL UNIQUE,             -- adapter-minted EntryId
    thread_id  TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    turn_id    TEXT REFERENCES turns(id) ON DELETE SET NULL,
    kind       TEXT NOT NULL,                    -- prompt | text | thought | tool | error | compaction | task_result
    data_json  TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX entries_thread ON entries(thread_id, seq);
CREATE INDEX entries_turn ON entries(turn_id);

CREATE VIRTUAL TABLE entries_fts USING fts5(text, content='', contentless_delete=1);
CREATE TRIGGER entries_fts_delete AFTER DELETE ON entries BEGIN
    DELETE FROM entries_fts WHERE rowid = old.seq;
END;

-- Thread-owned prompt attachments (images/files). Cleaned up automatically via ON DELETE CASCADE.
CREATE TABLE attachments (
    thread_id  TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    digest     TEXT NOT NULL,
    mime       TEXT NOT NULL,
    name       TEXT NOT NULL,
    data       BLOB NOT NULL,
    PRIMARY KEY (thread_id, digest)
) STRICT;

-- One-shot reminders (recurrence IS NULL) and recurring bot schedules (config-synced or dynamic).
CREATE TABLE timers (
    id          TEXT PRIMARY KEY,
    bot         TEXT NOT NULL,
    due_at      INTEGER NOT NULL,
    recurrence  TEXT,                            -- cron expr; NULL = one-shot reminder
    prompt      TEXT NOT NULL,
    reply_to    TEXT
) STRICT;
CREATE INDEX timers_due ON timers(due_at);

-- Subagents spawned by threads on this environment (targeting local or peer envs).
CREATE TABLE children (
    parent_id   TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    env         TEXT NOT NULL,
    child_id    TEXT NOT NULL,
    dedup_key   TEXT,                            -- `viz agent spawn --key`
    title       TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (parent_id, env, child_id),
    UNIQUE (parent_id, dedup_key)
) STRICT;
