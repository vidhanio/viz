-- 0002: upgrade deployed origin/main databases to the redesigned schema.
--
-- SQLx runs this migration and its `_sqlx_migrations` bookkeeping together in
-- one SQLite transaction. `Store::open` runs migrations on a dedicated single
-- connection with foreign key enforcement disabled so rebuilding referenced
-- tables cannot fire cascades. Any failed statement or foreign key guard rolls
-- back the schema, data, and version-2 bookkeeping row atomically.

-- Preserve the AUTOINCREMENT high-water mark for `turns` across its rebuild.
CREATE TEMP TABLE migration_sequence (
    name TEXT PRIMARY KEY,
    seq  INTEGER NOT NULL
) STRICT;

INSERT INTO migration_sequence (name, seq)
SELECT name, seq FROM sqlite_sequence WHERE name = 'turns';

CREATE TABLE threads_new (
    id           TEXT PRIMARY KEY,
    title        TEXT NOT NULL DEFAULT '',       -- auto-title fills only ''
    repo         TEXT NOT NULL,                  -- git main repo root of cwd, or cwd outside git
    cwd          TEXT NOT NULL,
    worktree     TEXT UNIQUE,                    -- managed worktree under $STATE/worktrees/
    harness      TEXT,
    -- desired settings (ThreadSettings); NULL takes the harness default
    model        TEXT,
    thinking     TEXT,
    options_json TEXT NOT NULL DEFAULT '{}',
    session_id   TEXT,                           -- native ACP session to resume; NULL -> fresh + seed
    parent_env   TEXT,
    parent_id    TEXT,
    bot          TEXT UNIQUE,                    -- non-null iff this is a bot home thread
    archived     INTEGER NOT NULL DEFAULT 0,
    unread       INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;

INSERT INTO threads_new (
    id, title, repo, cwd, worktree, harness, model, thinking, options_json,
    session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at
)
SELECT
    id,
    title,
    repo,
    cwd,
    worktree,
    harness,
    -- A legacy generic `model` option was applied after `threads.model` by the
    -- old session, so a non-blank valid option value takes precedence.
    COALESCE(
        CASE
            WHEN json_valid(options_json) AND json_type(options_json) = 'object' THEN (
                SELECT CASE
                    WHEN entry.type = 'text' THEN entry.value
                    ELSE json_extract(entry.value, '$.select')
                END
                FROM json_each(options_json) AS entry
                WHERE entry.key = 'model'
                  AND (
                      (
                          entry.type = 'text'
                          AND length(trim(
                              entry.value,
                              char(9) || char(10) || char(11) || char(12) || char(13) || ' '
                          )) > 0
                      )
                      OR (
                          entry.type = 'object'
                          AND json_type(entry.value, '$.select') = 'text'
                          AND length(trim(
                              json_extract(entry.value, '$.select'),
                              char(9) || char(10) || char(11) || char(12) || char(13) || ' '
                          )) > 0
                      )
                  )
                LIMIT 1
            )
        END,
        model
    ),
    CASE
        WHEN json_valid(options_json) AND json_type(options_json) = 'object' THEN (
            SELECT CASE
                WHEN entry.type = 'text' THEN entry.value
                ELSE json_extract(entry.value, '$.select')
            END
            FROM json_each(options_json) AS entry
            WHERE entry.key IN ('thinking', 'thought_level', 'reasoning_effort', 'effort')
              AND (
                  (
                      entry.type = 'text'
                      AND length(trim(
                          entry.value,
                          char(9) || char(10) || char(11) || char(12) || char(13) || ' '
                      )) > 0
                  )
                  OR (
                      entry.type = 'object'
                      AND json_type(entry.value, '$.select') = 'text'
                      AND length(trim(
                          json_extract(entry.value, '$.select'),
                          char(9) || char(10) || char(11) || char(12) || char(13) || ' '
                      )) > 0
                  )
              )
            ORDER BY CASE entry.key
                WHEN 'thinking' THEN 1
                WHEN 'thought_level' THEN 2
                WHEN 'reasoning_effort' THEN 3
                WHEN 'effort' THEN 4
                ELSE 5
            END
            LIMIT 1
        )
    END,
    CASE
        WHEN json_valid(options_json) AND json_type(options_json) = 'object'
            THEN json_remove(
                options_json,
                '$.mode',
                '$.model',
                '$.thinking',
                '$.thought_level',
                '$.effort',
                '$.reasoning_effort'
            )
        ELSE options_json
    END,
    session_id,
    parent_env,
    parent_id,
    bot,
    archived,
    unread,
    created_at,
    updated_at
FROM threads;

DROP TABLE threads;
ALTER TABLE threads_new RENAME TO threads;
CREATE INDEX threads_repo ON threads(repo);

-- Queued turns are replaced by steer-on-send; preserve them as cancelled rows.
UPDATE turns
SET status = 'cancelled',
    ended_at = COALESCE(ended_at, created_at)
WHERE status = 'queued';

CREATE TABLE turns_new (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    thread_id   TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    status      TEXT NOT NULL CHECK (status IN
                    ('running','completed','failed','cancelled','interrupted')),
    prompt_json TEXT NOT NULL,                   -- { text, attachments: [digest] }
    origin      TEXT NOT NULL DEFAULT 'user',    -- user | agent | discord | timer
    reply_to    TEXT,                            -- Discord channel id if replying to a DM
    error       TEXT,
    usage_json  TEXT,
    created_at  INTEGER NOT NULL,
    ended_at    INTEGER
) STRICT;

INSERT INTO turns_new (
    seq, id, thread_id, status, prompt_json, origin, reply_to, error,
    usage_json, created_at, ended_at
)
SELECT
    seq, id, thread_id, status, prompt_json, origin, reply_to, error,
    usage_json, created_at, ended_at
FROM turns;

DROP TABLE turns;
ALTER TABLE turns_new RENAME TO turns;
CREATE UNIQUE INDEX turns_one_running ON turns(thread_id) WHERE status = 'running';
CREATE INDEX turns_thread ON turns(thread_id, seq);

-- Restore a deleted-row high-water mark if the rebuilt table's max seq is
-- lower, or recreate the sequence row when no turns remain.
UPDATE sqlite_sequence
SET seq = (SELECT seq FROM migration_sequence WHERE name = 'turns')
WHERE name = 'turns'
  AND (SELECT seq FROM migration_sequence WHERE name = 'turns') > seq;

INSERT INTO sqlite_sequence (name, seq)
SELECT 'turns', seq
FROM migration_sequence
WHERE name = 'turns'
  AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'turns');

-- Abort before SQLx commits if a rebuild left any dangling foreign key.
CREATE TEMP TABLE migration_fk_check (
    ok INTEGER NOT NULL CHECK (ok = 1)
) STRICT;

INSERT INTO migration_fk_check (ok)
SELECT CASE
    WHEN EXISTS (SELECT 1 FROM pragma_foreign_key_check) THEN 0
    ELSE 1
END;

DROP TABLE migration_fk_check;
DROP TABLE migration_sequence;
