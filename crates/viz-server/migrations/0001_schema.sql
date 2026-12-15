-- The complete workspace schema. One migration file: single-user development
-- squashes rather than accreting incremental migrations.

-- The environment's own identity: one row, minted when the database is
-- created and kept for its lifetime.
CREATE TABLE environment (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    created_at INTEGER NOT NULL,
    CHECK (rowid = 1)
) STRICT;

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
    -- Null only for a bot home before any harness is configured for it.
    harness TEXT,
    cwd TEXT NOT NULL,
    project TEXT REFERENCES projects(path) ON DELETE SET NULL,
    worktree TEXT,
    parent BLOB CHECK (length(parent) = 16),
    parent_environment TEXT,
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    unread INTEGER NOT NULL DEFAULT 0 CHECK (unread IN (0, 1)),
    updated_at INTEGER NOT NULL,
    -- Display labels of the chosen model and thinking level, counting
    -- configure runs still queued (`shown_options`), as summaries show them.
    model TEXT,
    thinking TEXT,
    settled_at INTEGER,
    last_input_at INTEGER,
    -- The option values and launch selection the thread wants its session to
    -- hold: `{ options, selection }`.
    desired_json TEXT NOT NULL DEFAULT '{}'
        CHECK (json_valid(desired_json) AND json_type(desired_json) IS 'object'),
    -- Additional workspace directories the thread exposes to its harness.
    additional_directories_json TEXT NOT NULL DEFAULT '[]'
        CHECK (json_valid(additional_directories_json)
               AND json_type(additional_directories_json) IS 'array'),
    -- Why setup failed, until a session opens or the thread moves.
    setup_failure_reason TEXT CHECK (setup_failure_reason IN (
        'spawn', 'timeout', 'unsupported', 'invalid_option', 'auth', 'unknown'
    )),
    setup_failure_detail TEXT,
    -- The bot whose home this thread is. A home runs in the bot's own
    -- repository, so it has no project, worktree or parent.
    bot TEXT CHECK (length(bot) BETWEEN 1 AND 32),
    CHECK ((setup_failure_reason IS NULL) = (setup_failure_detail IS NULL)),
    CHECK (harness IS NOT NULL OR bot IS NOT NULL),
    CHECK (bot IS NULL OR (project IS NULL AND worktree IS NULL AND parent IS NULL))
) STRICT;

CREATE INDEX threads_project ON threads(project);
-- One home per bot.
CREATE UNIQUE INDEX threads_bot_home ON threads(bot) WHERE bot IS NOT NULL;
CREATE INDEX threads_parent ON threads(parent) WHERE parent IS NOT NULL;

-- The native harness sessions a thread continued in, in order. The open
-- segment is the thread's current one: the session its next prompt goes to,
-- and what that session last reported. A thread starts with one; a fresh
-- session opens another once the current one is used, and a move ends it.
-- `session_id` is set while the harness can restore the session; `cwd` is
-- the directory it runs in.
CREATE TABLE segments (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    -- Null only until a harness resolves before the segment has a session.
    harness TEXT,
    cwd TEXT NOT NULL,
    session_id TEXT,
    -- How this segment began: `'fresh'` owes prior history until a context-bearing
    -- run is taken; `'fork'` already holds the source session's history.
    origin TEXT NOT NULL DEFAULT 'fresh' CHECK (origin IN ('fresh', 'fork')),
    -- What the segment's harness session last reported: `{ options, commands,
    -- attachments, can_fork, title, usage }`.
    observed_json TEXT NOT NULL DEFAULT '{}'
        CHECK (json_valid(observed_json) AND json_type(observed_json) IS 'object'),
    opened_at INTEGER NOT NULL,
    closed_at INTEGER,
    UNIQUE (id, thread),
    CHECK (harness IS NOT NULL OR session_id IS NULL)
) STRICT;

CREATE UNIQUE INDEX segments_current ON segments(thread) WHERE closed_at IS NULL;
-- One segment per harness session.
CREATE UNIQUE INDEX segments_session ON segments(harness, session_id) WHERE session_id IS NOT NULL;

CREATE TRIGGER threads_first_segment
AFTER INSERT ON threads
BEGIN
    INSERT INTO segments (id, thread, harness, cwd, opened_at)
    VALUES (randomblob(16), new.id, new.harness, new.cwd, new.updated_at);
END;

CREATE TRIGGER segments_closed_is_final
BEFORE UPDATE ON segments
WHEN old.closed_at IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'a closed segment keeps what it was');
END;

-- A segment cannot close while a run still executes in it.
CREATE TRIGGER segments_close_without_running_run
BEFORE UPDATE OF closed_at ON segments
WHEN new.closed_at IS NOT NULL
 AND EXISTS (SELECT 1 FROM runs WHERE segment = old.id AND status = 'running')
BEGIN
    SELECT RAISE(ABORT, 'a segment cannot close while a run is running in it');
END;

CREATE TABLE runs (
    -- Durable ordering: a thread executes queued work by (priority DESC,
    -- seq ASC). Internal work kinds (`configure`, `switch`, `open`, `repo`)
    -- are ordered in the same queue as prompts.
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL
        CHECK (kind IN (
            'prompt', 'resume', 'unprompted', 'reminder', 'schedule', 'message',
            'flush', 'compact', 'configure', 'switch', 'open', 'repo'
        )),
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    -- 0 for normal work; 1 for a recovery continuation, which runs ahead.
    priority INTEGER NOT NULL DEFAULT 0 CHECK (priority IN (0, 1)),
    -- The configuration a `configure` or `switch` run applies: a JSON
    -- object `{ harness: string|null, changes: [{ option, value }] }`.
    configuration TEXT CHECK (configuration IS NULL OR (
        json_valid(configuration)
        AND json_type(configuration) IS 'object'
        AND json_type(configuration, '$.changes') IS 'array'
    )),
    -- The repository operation a `repo` run applies: exactly one of
    -- `{ revert: { revision: string } }` or
    -- `{ integrate_dream: { dream: string } }`.
    repo_op TEXT CHECK (
        (kind = 'repo') = (repo_op IS NOT NULL)
        AND (repo_op IS NULL OR (
            json_valid(repo_op)
            AND json_type(repo_op) IS 'object'
            AND (
                (json_type(repo_op, '$.revert') IS 'object'
                 AND json_type(repo_op, '$.revert.revision') IS 'text'
                 AND json_type(repo_op, '$.integrate_dream') IS NULL)
                OR
                (json_type(repo_op, '$.integrate_dream') IS 'object'
                 AND json_type(repo_op, '$.integrate_dream.dream') IS 'text'
                 AND json_type(repo_op, '$.revert') IS NULL
                 AND length(json_extract(repo_op, '$.integrate_dream.dream')) = 40
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 1, 4) = 'drm_'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 13, 1) = '-'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 18, 1) = '-'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 23, 1) = '-'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 28, 1) = '-'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 5, 8)
                     NOT GLOB '*[^0-9a-f]*'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 14, 4)
                     NOT GLOB '*[^0-9a-f]*'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 19, 4)
                     NOT GLOB '*[^0-9a-f]*'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 24, 4)
                     NOT GLOB '*[^0-9a-f]*'
                 AND substr(json_extract(repo_op, '$.integrate_dream.dream'), 29, 12)
                     NOT GLOB '*[^0-9a-f]*')
            )
        ))
    ),
    -- The prompt, serialized as JSON (`viz_protocol::Prompt`). Its
    -- attachment references are `blob_refs`.
    prompt_json TEXT NOT NULL CHECK (
        json_valid(prompt_json)
        AND json_type(prompt_json) IS 'object'
        AND json_type(prompt_json, '$.text') IS 'text'
        AND json_type(prompt_json, '$.refs') IS 'array'
    ),
    prompt_entry BLOB CHECK (length(prompt_entry) = 16),
    end_entry BLOB CHECK (length(end_entry) = 16),
    answer TEXT,
    error TEXT,
    -- The turn's usage; a run without any reported usage has none.
    usage_context_used INTEGER CHECK (usage_context_used >= 0),
    usage_context_size INTEGER CHECK (usage_context_size >= 0),
    usage_cost_currency TEXT,
    usage_cost_amount REAL,
    usage_total_tokens INTEGER CHECK (usage_total_tokens >= 0),
    usage_input_tokens INTEGER CHECK (usage_input_tokens >= 0),
    usage_output_tokens INTEGER CHECK (usage_output_tokens >= 0),
    usage_thought_tokens INTEGER CHECK (usage_thought_tokens >= 0),
    usage_cached_read_tokens INTEGER CHECK (usage_cached_read_tokens >= 0),
    usage_cached_write_tokens INTEGER CHECK (usage_cached_write_tokens >= 0),
    failure_reason TEXT CHECK (failure_reason IN (
        'transient', 'rate_limited', 'quota_exhausted', 'auth', 'policy',
        'context_exhausted', 'refused', 'invalid', 'harness_lost'
    )),
    failure_certainty TEXT CHECK (failure_certainty IN (
        'not_delivered', 'rejected_before_execution', 'possibly_executed', 'completed'
    )),
    -- How committing the bot files the run changed ended, when it is a bot's
    -- home run: exactly one of `{ committed: { commit: string } }` or
    -- `{ failed: { error: string } }`, recorded only once the run settles.
    checkpoint TEXT CHECK (
        checkpoint IS NULL OR (
            status IN ('completed', 'failed', 'cancelled', 'interrupted')
            AND json_valid(checkpoint)
            AND json_type(checkpoint) IS 'object'
            AND (
                (json_type(checkpoint, '$.committed') IS 'object'
                 AND json_type(checkpoint, '$.committed.commit') IS 'text'
                 AND json_type(checkpoint, '$.failed') IS NULL)
                OR
                (json_type(checkpoint, '$.failed') IS 'object'
                 AND json_type(checkpoint, '$.failed.error') IS 'text'
                 AND json_type(checkpoint, '$.committed') IS NULL)
            )
        )
    ),
    retry_at INTEGER,
    stop_requested_at INTEGER,
    steers BLOB CHECK (length(steers) = 16),
    -- The interrupted prompt run a resume or flush continuation retries
    -- first: on a harness that deduplicates prompts, it is resent under its
    -- original turn and only continued if it already ran. It is a run of the
    -- same thread, so the two leave together when the thread is deleted, the
    -- only way a run is.
    retries BLOB CHECK (length(retries) = 16),
    -- The ACP session and message a v2 harness accepted the run's prompt
    -- as. A v1 harness never confirms a prompt, so its runs have none.
    accepted_session TEXT,
    accepted_message TEXT,
    -- The segment it ran in and the model it ran with (`held_model`, not
    -- `threads.model`), bound when it starts. A segment of its own thread,
    -- and once bound, its only one: the output and settlement of the run
    -- commit only to the attempt that names it.
    -- A run a fork copied keeps neither.
    segment BLOB,
    model TEXT,
    -- What the run sent its segment's session, frozen in the transaction
    -- that bound it there: a JSON object holding the exact prompt message
    -- (its turn key, frozen content blocks, prompt and what it told of a
    -- bot), and any interrupted prompt of the same segment it replays first
    -- under that prompt's own key. A retry replays these bytes; nothing
    -- re-renders them.
    delivery TEXT CHECK (delivery IS NULL OR (
        json_valid(delivery) AND json_type(delivery) IS 'object'
        AND json_type(delivery, '$.message') IS 'object'
        AND json_type(delivery, '$.message.turn') IS 'text'
        AND length(json_extract(delivery, '$.message.turn')) > 0
        AND json_type(delivery, '$.message.blocks') IS 'array'
        AND json_type(delivery, '$.message.prompt') IS 'object'
    )),
    -- Which frozen message the run's turn actually delivered.
    delivered_message TEXT CHECK (delivered_message IN ('own', 'replay')),
    CHECK ((accepted_session IS NULL) = (accepted_message IS NULL)),
    CHECK (segment IS NOT NULL OR model IS NULL),
    CHECK (delivery IS NULL OR segment IS NOT NULL),
    -- A queued run holds no delivery.
    CHECK (delivery IS NULL OR status <> 'queued'),
    -- A bound prompt run always holds its frozen delivery.
    CHECK (kind IN ('configure', 'switch', 'open', 'repo', 'unprompted')
           OR segment IS NULL OR delivery IS NOT NULL),
    -- A repository run never delivered a prompt and has no delivery.
    CHECK (kind <> 'repo'
           OR (delivered_message IS NULL AND delivery IS NULL)),
    -- A running prompt run has a start entry, its segment, and its delivery.
    CHECK (kind NOT IN ('prompt', 'resume', 'reminder', 'schedule', 'message', 'flush', 'compact')
           OR status <> 'running'
           OR (prompt_entry IS NOT NULL AND segment IS NOT NULL AND delivery IS NOT NULL)),
    -- A running unprompted run is bound to its segment.
    CHECK (kind <> 'unprompted' OR status <> 'running' OR segment IS NOT NULL),
    FOREIGN KEY (segment, thread) REFERENCES segments(id, thread),
    FOREIGN KEY (retries, thread) REFERENCES runs(id, thread),
    CHECK (retries IS NULL OR kind IN ('resume', 'flush')),
    CHECK (priority = 0 OR kind IN ('resume', 'flush')),
    CHECK ((kind IN ('configure', 'switch')) = (configuration IS NOT NULL)),
    -- A switch names the harness it moves to; a configure changes options of
    -- the current one and changes at least one.
    CHECK (kind <> 'switch' OR json_type(configuration, '$.harness') IS 'text'),
    CHECK (kind <> 'configure' OR (
        json_type(configuration, '$.harness') IS 'null'
        AND json_array_length(configuration, '$.changes') > 0
    )),
    -- Control and repository work (`configure`, `switch`, `open`, `repo`)
    -- carries no prompt and never runs a turn. A repository run claims
    -- `running` before its Git operation; the others go straight from
    -- queued to their outcome.
    CHECK (kind NOT IN ('configure', 'switch', 'open', 'repo') OR (
        status IN ('queued', 'running', 'completed', 'failed', 'cancelled')
        AND (kind = 'repo' OR status <> 'running')
        AND json_type(prompt_json, '$.text') IS 'text'
        AND json_extract(prompt_json, '$.text') = ''
        AND json_type(prompt_json, '$.refs') IS 'array'
        AND json_array_length(prompt_json, '$.refs') = 0
        AND prompt_entry IS NULL AND end_entry IS NULL
        AND answer IS NULL AND segment IS NULL AND delivery IS NULL AND steers IS NULL
        AND accepted_message IS NULL AND failure_reason IS NULL
        AND usage_context_used IS NULL AND usage_total_tokens IS NULL
        AND usage_cost_amount IS NULL AND stop_requested_at IS NULL
    )),
    CHECK (
        (status IN ('queued', 'running') AND end_entry IS NULL AND error IS NULL)
        OR (status = 'completed' AND error IS NULL
            AND ((kind IN ('configure', 'switch', 'open', 'repo') AND end_entry IS NULL)
                 OR (kind NOT IN ('configure', 'switch', 'open', 'repo')
                     AND end_entry IS NOT NULL)))
        OR (status = 'failed' AND error IS NOT NULL)
        OR status IN ('cancelled', 'interrupted')
    ),
    CHECK ((failure_reason IS NULL) = (failure_certainty IS NULL)),
    CHECK (retry_at IS NULL OR failure_reason IS NOT NULL),
    CHECK ((usage_context_used IS NULL) = (usage_context_size IS NULL)),
    CHECK ((usage_cost_currency IS NULL) = (usage_cost_amount IS NULL)),
    CHECK ((usage_total_tokens IS NULL) = (usage_input_tokens IS NULL)
       AND (usage_total_tokens IS NULL) = (usage_output_tokens IS NULL)),
    CHECK (usage_total_tokens IS NOT NULL
        OR (usage_thought_tokens IS NULL AND usage_cached_read_tokens IS NULL
            AND usage_cached_write_tokens IS NULL)),
    UNIQUE (id, thread)
) STRICT;

-- A thread runs one attempt at a time.
CREATE UNIQUE INDEX runs_one_running_per_thread ON runs(thread) WHERE status = 'running';
CREATE INDEX runs_thread ON runs(thread, seq DESC);
CREATE INDEX runs_queue ON runs(thread, priority DESC, seq) WHERE status = 'queued';
CREATE INDEX runs_settled ON runs(thread, end_entry DESC) WHERE end_entry IS NOT NULL;
CREATE INDEX runs_steers ON runs(steers) WHERE steers IS NOT NULL;

-- Prompt-like runs queued or running: the thread is working on a turn. A
-- summary and the detailed state both read status from this.
CREATE VIEW runs_working AS
SELECT id, thread FROM runs
 WHERE status IN ('queued', 'running')
   AND kind NOT IN ('configure', 'switch', 'open', 'repo');

-- Prompt runs the harness shows it took: it completed, a v2 harness accepted
-- it, or it delivered output. A bare `/compact` is excluded because it
-- neither carries nor consumes the segment's handoff context. What a
-- segment's session has seen follows from these.
CREATE VIEW runs_taken AS
SELECT id, thread, segment, seq FROM runs
 WHERE kind NOT IN ('configure', 'switch', 'open', 'repo', 'compact')
   AND (status = 'completed' OR accepted_message IS NOT NULL OR delivered_message IS NOT NULL);

-- A run that ended keeps how it ended; recovery and settlement only move a
-- run forward, and the first settlement wins.

-- A resume retries only an interrupted prompt, and a flush continuation
-- only an interrupted flush; each keeps the link it was queued with.
CREATE TRIGGER runs_retry_an_interrupted_prompt
BEFORE INSERT ON runs
WHEN new.retries IS NOT NULL
 AND NOT EXISTS (
     SELECT 1 FROM runs retried
     WHERE retried.id = new.retries
       AND retried.status = 'interrupted'
       AND (
           (new.kind = 'resume'
            AND retried.kind IN ('prompt', 'reminder', 'schedule', 'message', 'flush', 'compact'))
           OR (new.kind = 'flush' AND retried.kind = 'flush')
       )
 )
BEGIN
    SELECT RAISE(ABORT, 'a resume or flush retries an interrupted prompt');
END;

CREATE TRIGGER runs_retry_link_is_fixed
BEFORE UPDATE OF retries ON runs
WHEN new.retries IS NOT old.retries
BEGIN
    SELECT RAISE(ABORT, 'a run keeps the prompt it retries');
END;

-- A run keeps its place in the queue, what it is, and the configuration it
-- applies. The trigger fires on every update, since `seq` is the rowid and
-- an update naming only `rowid` would slip past `UPDATE OF seq`.
CREATE TRIGGER runs_order_is_fixed
BEFORE UPDATE ON runs
WHEN new.id IS NOT old.id OR new.seq IS NOT old.seq OR new.priority IS NOT old.priority
  OR new.thread IS NOT old.thread OR new.kind IS NOT old.kind
  OR new.configuration IS NOT old.configuration OR new.repo_op IS NOT old.repo_op
BEGIN
    SELECT RAISE(ABORT, 'a run keeps its id, thread, kind, configuration, repository operation and place in the queue');
END;

-- A repository operation has only its single variant and that variant's
-- single field, as a JSON object with no extra, duplicate, or null keys.
CREATE TRIGGER runs_repo_op_valid
BEFORE INSERT ON runs
WHEN new.repo_op IS NOT NULL
 AND (
     (SELECT count(*) FROM json_each(new.repo_op)) <> 1
     OR (json_type(new.repo_op, '$.revert') IS 'object'
         AND ((SELECT count(*) FROM json_each(new.repo_op, '$.revert')) <> 1
              OR EXISTS (SELECT 1 FROM json_each(new.repo_op, '$.revert')
                         WHERE key <> 'revision')))
     OR (json_type(new.repo_op, '$.integrate_dream') IS 'object'
         AND ((SELECT count(*) FROM json_each(new.repo_op, '$.integrate_dream')) <> 1
              OR EXISTS (SELECT 1 FROM json_each(new.repo_op, '$.integrate_dream')
                         WHERE key <> 'dream')))
 )
BEGIN
    SELECT RAISE(ABORT, 'a repository operation has only its operation');
END;

-- A repository run claims running before it can complete, and a running
-- repository run only settles as completed or failed.
CREATE TRIGGER runs_repo_status_moves
BEFORE UPDATE OF status ON runs
WHEN old.kind = 'repo'
 AND ((old.status = 'queued' AND new.status = 'completed')
      OR (old.status = 'running' AND new.status NOT IN ('completed', 'failed')))
BEGIN
    SELECT RAISE(ABORT, 'a repo run claims running before completing');
END;

-- Each configuration change is `{ option: string, value: { select: string }
-- | { boolean: bool } }`. A CHECK cannot read `json_each`, so the elements are
-- checked here.
CREATE TRIGGER runs_configuration_changes_are_well_formed
BEFORE INSERT ON runs
WHEN new.configuration IS NOT NULL
 AND EXISTS (SELECT 1 FROM json_each(new.configuration, '$.changes')
             WHERE json_type(value) IS NOT 'object'
                OR json_type(value, '$.option') IS NOT 'text'
                OR json_type(value, '$.value') IS NOT 'object'
                OR (json_type(value, '$.value.select') IS NOT 'text'
                    AND ifnull(json_type(value, '$.value.boolean'), '') NOT IN ('true', 'false'))
                OR (json_type(value, '$.value.select') IS NOT NULL
                    AND json_type(value, '$.value.boolean') IS NOT NULL))
BEGIN
    SELECT RAISE(ABORT, 'a configuration change names a text option and one value');
END;

-- A run's segment, once bound, is the one it ran in.
CREATE TRIGGER runs_segment_is_fixed
BEFORE UPDATE OF segment ON runs
WHEN old.segment IS NOT NULL AND new.segment IS NOT old.segment
BEGIN
    SELECT RAISE(ABORT, 'a run keeps the segment it was bound to');
END;

-- What a run sent is a fact: once frozen, a retry replays it as it was.
CREATE TRIGGER runs_delivery_is_frozen
BEFORE UPDATE OF delivery ON runs
WHEN old.delivery IS NOT NULL AND new.delivery IS NOT old.delivery
BEGIN
    SELECT RAISE(ABORT, 'a run keeps the delivery it was sent');
END;

-- A run freezes its delivery only while it is running.
CREATE TRIGGER runs_delivery_starts_running
BEFORE UPDATE OF delivery ON runs
WHEN old.delivery IS NULL AND new.delivery IS NOT NULL AND new.status <> 'running'
BEGIN
    SELECT RAISE(ABORT, 'a run first freezes its delivery while running');
END;

CREATE TRIGGER runs_delivery_inserted_running
BEFORE INSERT ON runs
WHEN new.delivery IS NOT NULL AND new.status <> 'running'
BEGIN
    SELECT RAISE(ABORT, 'a run first freezes its delivery while running');
END;

CREATE TRIGGER runs_terminal_is_final
BEFORE UPDATE OF status ON runs
WHEN old.status IN ('completed', 'failed', 'cancelled', 'interrupted')
 AND new.status <> old.status
BEGIN
    SELECT RAISE(ABORT, 'a terminal run keeps its status');
END;

-- A settled checkpoint is evidence of what Git did; it never changes.
CREATE TRIGGER runs_terminal_checkpoint_is_final
BEFORE UPDATE OF checkpoint ON runs
WHEN old.status IN ('completed', 'failed', 'cancelled', 'interrupted')
 AND new.checkpoint IS NOT old.checkpoint
BEGIN
    SELECT RAISE(ABORT, 'a settled run keeps its checkpoint');
END;

-- Only a bot's home thread executes repository work.
CREATE TRIGGER runs_repo_requires_bot_home
BEFORE INSERT ON runs
WHEN new.kind = 'repo'
 AND NOT EXISTS (SELECT 1 FROM threads WHERE id = new.thread AND bot IS NOT NULL)
BEGIN
    SELECT RAISE(ABORT, 'a repo run requires a bot home');
END;

-- A bot's reminder to itself, due at `due` (Unix milliseconds). It settles
-- once: coming due queues `run` in the bot's home, unless cancelled first.
-- A fired reminder goes with its run.
CREATE TABLE reminders (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    bot TEXT NOT NULL CHECK (length(bot) BETWEEN 1 AND 32),
    due INTEGER NOT NULL,
    text TEXT NOT NULL CHECK (length(text) BETWEEN 1 AND 4096),
    -- The Discord DM a reminder was set from, as a JSON object.
    origin_json TEXT CHECK (
        origin_json IS NULL OR (
            json_valid(origin_json) AND json_type(origin_json) IS 'object'
        )
    ),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'fired', 'cancelled')),
    run BLOB UNIQUE REFERENCES runs(id) ON DELETE CASCADE,
    CHECK ((state = 'fired') = (run IS NOT NULL))
) STRICT;

CREATE INDEX reminders_due ON reminders(due) WHERE state = 'pending';
CREATE INDEX reminders_of_bot ON reminders(bot, id);

CREATE TRIGGER reminders_settle_once
BEFORE UPDATE ON reminders
WHEN old.state <> 'pending' OR new.id IS NOT old.id OR new.bot IS NOT old.bot
  OR new.due IS NOT old.due OR new.text IS NOT old.text
  OR new.origin_json IS NOT old.origin_json
BEGIN
    SELECT RAISE(ABORT, 'a reminder settles once');
END;

CREATE TRIGGER reminders_fire_a_reminder_run
BEFORE UPDATE OF run ON reminders
WHEN new.run IS NOT NULL
 AND NOT EXISTS (SELECT 1 FROM runs WHERE id = new.run AND kind = 'reminder')
BEGIN
    SELECT RAISE(ABORT, 'a reminder fires a reminder run');
END;

-- Each occurrence of a bot's schedule that fired, or the time a schedule
-- was anchored when first seen or past its grace window. Schedules themselves
-- live in the bot's declaration or its repository's `schedules.toml`,
-- namespaced by `source`. `scheduled` is the occurrence or anchor (Unix
-- milliseconds), and the latest one per schedule is where the next is
-- counted from.
CREATE TABLE schedule_firings (
    bot TEXT NOT NULL CHECK (length(bot) BETWEEN 1 AND 32),
    source TEXT NOT NULL CHECK (source IN ('config', 'repo')),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    scheduled INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('anchored', 'fired')),
    run BLOB UNIQUE CHECK (run IS NULL OR length(run) = 16),
    PRIMARY KEY (bot, source, name, scheduled),
    CHECK ((kind = 'anchored' AND run IS NULL) OR (kind = 'fired' AND run IS NOT NULL))
) STRICT;

CREATE TRIGGER schedule_firings_fire_a_schedule_run
BEFORE INSERT ON schedule_firings
WHEN new.kind = 'fired'
 AND NOT EXISTS (
     SELECT 1 FROM runs r JOIN threads t ON t.id = r.thread
     WHERE r.id = new.run AND r.kind = 'schedule'
       AND (
           t.bot = new.bot
           OR EXISTS (
               SELECT 1 FROM threads home
               WHERE home.id = t.parent AND home.bot = new.bot
           )
       )
 )
BEGIN
    SELECT RAISE(ABORT, 'a firing queues a schedule run');
END;

CREATE TRIGGER schedule_firings_are_fixed
BEFORE UPDATE ON schedule_firings
WHEN new.bot IS NOT old.bot OR new.source IS NOT old.source
  OR new.name IS NOT old.name OR new.scheduled IS NOT old.scheduled
  OR new.kind IS NOT old.kind OR new.run IS NOT old.run
BEGIN
    SELECT RAISE(ABORT, 'a firing is fixed');
END;

-- A Discord direct message a bot received from its owner, by Discord's ID,
-- so a repeated gateway event is taken once. `channel` is the DM it came in.
CREATE TABLE discord_messages (
    bot TEXT NOT NULL CHECK (length(bot) BETWEEN 1 AND 32),
    message TEXT NOT NULL CHECK (length(message) BETWEEN 1 AND 32),
    channel TEXT NOT NULL CHECK (length(channel) BETWEEN 1 AND 32),
    PRIMARY KEY (bot, message)
) STRICT;

CREATE TRIGGER discord_messages_are_fixed
BEFORE UPDATE ON discord_messages
BEGIN
    SELECT RAISE(ABORT, 'a received message is fixed');
END;

-- The received message a run answers in its DM: the message run it queued,
-- and each continuation of that run's work.
CREATE TABLE discord_destinations (
    run BLOB PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    bot TEXT NOT NULL,
    message TEXT NOT NULL,
    FOREIGN KEY (bot, message) REFERENCES discord_messages(bot, message)
) STRICT;

CREATE INDEX discord_destinations_message ON discord_destinations(bot, message);

CREATE TRIGGER discord_destinations_answer_a_message
BEFORE INSERT ON discord_destinations
WHEN NOT EXISTS (
    SELECT 1 FROM runs
    WHERE id = new.run AND kind IN ('message', 'resume', 'reminder')
)
BEGIN
    SELECT RAISE(ABORT, 'a message, its continuation or a reminder answers a message');
END;

CREATE TRIGGER discord_destinations_are_fixed
BEFORE UPDATE ON discord_destinations
BEGIN
    SELECT RAISE(ABORT, 'a destination is fixed');
END;

-- One part of a bot's answer to a received message, decided in the
-- transaction that settled the run answering it, and sent to the message's
-- DM in order. `attempted` is when the first send began, recorded before
-- it: a send cut short or lost is sent again with the same nonce while
-- Discord still deduplicates it, and is `uncertain` after. `failed` is a
-- send Discord refused. `sent` is Discord's ID for it. A notice for a run
-- that never started says no entry.
CREATE TABLE discord_outbox (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    bot TEXT NOT NULL,
    answers TEXT NOT NULL,
    part INTEGER NOT NULL CHECK (part >= 0),
    channel TEXT NOT NULL CHECK (length(channel) BETWEEN 1 AND 32),
    text TEXT NOT NULL CHECK (length(text) > 0),
    -- The run whose answer or reply this part carries.
    run BLOB NOT NULL CHECK (length(run) = 16),
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'sending', 'sent', 'uncertain', 'failed')),
    attempted INTEGER,
    sent TEXT CHECK (length(sent) BETWEEN 1 AND 32),
    error TEXT,
    -- The entry it says, which a reaction to it lands on: its run's end.
    entry BLOB REFERENCES entries(id) ON DELETE SET NULL,
    -- `answer` is a run's final answer to a message (a message and a later
    -- reminder may both answer it); `reply` is a bot's quote-reply, keyed by
    -- its entry.
    kind TEXT NOT NULL DEFAULT 'answer' CHECK (kind IN ('answer', 'reply')),
    FOREIGN KEY (bot, answers) REFERENCES discord_messages(bot, message),
    CHECK ((state = 'sent') = (sent IS NOT NULL)),
    CHECK ((state = 'pending') = (attempted IS NULL)),
    CHECK ((state = 'failed') = (error IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX discord_outbox_one_answer ON discord_outbox(bot, run, part)
    WHERE kind = 'answer';

CREATE INDEX discord_outbox_unsent ON discord_outbox(bot, id)
    WHERE state IN ('pending', 'sending');

CREATE TRIGGER discord_outbox_keeps_what_it_sends
BEFORE UPDATE ON discord_outbox
WHEN new.id IS NOT old.id OR new.bot IS NOT old.bot OR new.answers IS NOT old.answers
  OR new.part IS NOT old.part OR new.channel IS NOT old.channel OR new.text IS NOT old.text
  OR new.run IS NOT old.run OR new.kind IS NOT old.kind
  OR (old.attempted IS NOT NULL AND new.attempted IS NOT old.attempted)
BEGIN
    SELECT RAISE(ABORT, 'an outbox part keeps what it sends');
END;

CREATE TRIGGER discord_outbox_settles_once
BEFORE UPDATE OF state ON discord_outbox
WHEN old.state IN ('sent', 'uncertain', 'failed') AND new.state IS NOT old.state
BEGIN
    SELECT RAISE(ABORT, 'a settled outbox part stays settled');
END;

-- The emoji reactions on an entry, a set per author: the owner's, from
-- Discord, and the bot's, from its `react` tool or the echo of its own.
-- `told` is the run whose context first told the bot of its owner's.
CREATE TABLE reactions (
    entry BLOB NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    author TEXT NOT NULL CHECK (author IN ('owner', 'bot')),
    emoji TEXT NOT NULL CHECK (length(emoji) BETWEEN 1 AND 64),
    told BLOB REFERENCES runs(id) ON DELETE SET NULL,
    PRIMARY KEY (entry, author, emoji),
    CHECK (author = 'owner' OR told IS NULL)
) STRICT;

CREATE TRIGGER reaction_added AFTER INSERT ON reactions BEGIN
    UPDATE entries SET rev = rev + 1 WHERE id = new.entry;
END;

CREATE TRIGGER reaction_removed AFTER DELETE ON reactions BEGIN
    UPDATE entries SET rev = rev + 1 WHERE id = old.entry;
END;

CREATE VIEW entry_history AS
SELECT entries.*,
       (SELECT json_group_array(json_object('author', author, 'emoji', emoji)
                                ORDER BY author DESC, emoji)
          FROM reactions WHERE entry = entries.id) AS reactions
FROM entries;

CREATE TRIGGER reactions_are_told_once
BEFORE UPDATE ON reactions
WHEN new.entry IS NOT old.entry OR new.author IS NOT old.author OR new.emoji IS NOT old.emoji
  OR (old.told IS NOT NULL AND new.told IS NOT NULL AND new.told IS NOT old.told)
BEGIN
    SELECT RAISE(ABORT, 'a reaction is fixed once told');
END;

-- A bot's reaction to add on Discord, decided with the reaction itself, on
-- the message its entry came from. Adding a reaction twice changes
-- nothing, so it is retried until Discord has it (`applied`) or refuses.
CREATE TABLE discord_reactions (
    entry BLOB NOT NULL,
    author TEXT NOT NULL DEFAULT 'bot' CHECK (author = 'bot'),
    emoji TEXT NOT NULL,
    bot TEXT NOT NULL,
    channel TEXT NOT NULL CHECK (length(channel) BETWEEN 1 AND 32),
    message TEXT NOT NULL CHECK (length(message) BETWEEN 1 AND 32),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'applied', 'refused')),
    error TEXT,
    PRIMARY KEY (entry, author, emoji),
    FOREIGN KEY (entry, author, emoji) REFERENCES reactions(entry, author, emoji)
        ON DELETE CASCADE,
    CHECK ((state = 'refused') = (error IS NOT NULL))
) STRICT;

CREATE INDEX discord_reactions_pending ON discord_reactions(bot) WHERE state = 'pending';

CREATE TRIGGER discord_reactions_settle_once
BEFORE UPDATE ON discord_reactions
WHEN old.state <> 'pending' OR new.entry IS NOT old.entry OR new.emoji IS NOT old.emoji
  OR new.bot IS NOT old.bot OR new.channel IS NOT old.channel OR new.message IS NOT old.message
BEGIN
    SELECT RAISE(ABORT, 'a Discord reaction settles once');
END;

-- A bot's dream: a thread working in a worktree of the bot's repository,
-- merged back when it finishes. `trigger` and `key` say what started it,
-- once. `base` is the bot's revision it started from, once its worktree
-- exists; `through` is the newest home entry it was told of, where the
-- next dream starts. Whether its thread finished is read from its runs.
-- `result` is its branch's final commit once settled with its changes.
CREATE TABLE dreams (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    bot TEXT NOT NULL CHECK (length(bot) BETWEEN 1 AND 32),
    trigger TEXT NOT NULL CHECK (trigger IN ('manual', 'idle', 'schedule', 'compaction', 'rotation')),
    key TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 128),
    base TEXT CHECK (length(base) BETWEEN 40 AND 64),
    through BLOB CHECK (length(through) = 16),
    thread BLOB UNIQUE REFERENCES threads(id) ON DELETE SET NULL,
    -- The home repo run integrating this dream, decided once; null while no
    -- integration is queued or after it settles.
    integration_run BLOB UNIQUE REFERENCES runs(id) ON DELETE SET NULL
        CHECK (integration_run IS NULL OR length(integration_run) = 16),
    -- When a failed integration may be retried (Unix milliseconds).
    integration_retry_at INTEGER,
    state TEXT NOT NULL DEFAULT 'preparing'
        CHECK (state IN ('preparing', 'dreaming', 'integrated', 'conflicted', 'discarded')),
    result TEXT CHECK (length(result) BETWEEN 40 AND 64),
    UNIQUE (bot, trigger, key),
    CHECK ((state = 'preparing') = (base IS NULL)),
    CHECK ((state IN ('integrated', 'conflicted')) = (result IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX dreams_one_at_a_time ON dreams(bot)
    WHERE state IN ('preparing', 'dreaming');

CREATE TRIGGER dreams_move_forward
BEFORE UPDATE OF state ON dreams
WHEN NOT (
    (old.state = 'preparing' AND new.state = 'dreaming')
    OR (old.state = 'dreaming' AND new.state IN ('integrated', 'conflicted', 'discarded'))
    OR old.state = new.state
)
BEGIN
    SELECT RAISE(ABORT, 'a dream only moves forward');
END;

CREATE TRIGGER dreams_keep_what_started_them
BEFORE UPDATE ON dreams
WHEN new.id IS NOT old.id OR new.bot IS NOT old.bot OR new.trigger IS NOT old.trigger
  OR new.key IS NOT old.key OR (old.base IS NOT NULL AND new.base IS NOT old.base)
  OR (old.through IS NOT NULL AND new.through IS NOT old.through)
BEGIN
    SELECT RAISE(ABORT, 'a dream keeps what started it');
END;

-- An integration run is a repo run on the same bot's home thread.
CREATE TRIGGER dreams_integration_run_is_repo
BEFORE UPDATE OF integration_run ON dreams
WHEN new.integration_run IS NOT NULL
 AND NOT EXISTS (
     SELECT 1 FROM runs r JOIN threads t ON t.id = r.thread
      WHERE r.id = new.integration_run AND r.kind = 'repo' AND t.bot = new.bot
       AND json_extract(r.repo_op, '$.integrate_dream.dream') = lower(
           'drm_' || substr(hex(new.id), 1, 8) || '-' || substr(hex(new.id), 9, 4)
           || '-' || substr(hex(new.id), 13, 4) || '-'
           || substr(hex(new.id), 17, 4) || '-'
           || substr(hex(new.id), 21, 12))
 )
BEGIN
    SELECT RAISE(ABORT, 'a dream integrates through its bot home repo run');
END;

CREATE TRIGGER dreams_integration_run_inserted_is_repo
BEFORE INSERT ON dreams
WHEN new.integration_run IS NOT NULL
 AND NOT EXISTS (
     SELECT 1 FROM runs r JOIN threads t ON t.id = r.thread
      WHERE r.id = new.integration_run AND r.kind = 'repo' AND t.bot = new.bot
        AND json_extract(r.repo_op, '$.integrate_dream.dream') = lower(
            'drm_' || substr(hex(new.id), 1, 8) || '-' || substr(hex(new.id), 9, 4)
            || '-' || substr(hex(new.id), 13, 4) || '-'
            || substr(hex(new.id), 17, 4) || '-'
            || substr(hex(new.id), 21, 12))
 )
BEGIN
    SELECT RAISE(ABORT, 'a dream integrates through its bot home repo run');
END;

-- A request belongs to a run of its own thread.
CREATE TABLE run_requests (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    thread BLOB NOT NULL,
    run BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    -- The complete body, serialized as JSON (`viz_protocol::RequestBody`):
    -- either `{ "question": { "message": ..., "fields": [...] } }` or
    -- `{ "url": { "message": ..., "url": ..., "elicitation_id": ... } }`.
    body_json TEXT NOT NULL CHECK (
        json_valid(body_json)
        AND json_type(body_json) IS 'object'
        AND (
            (json_type(body_json, '$.question') IS 'object'
             AND json_type(body_json, '$.question.message') IS 'text'
             AND json_type(body_json, '$.question.fields') IS 'array'
             AND json_type(body_json, '$.url') IS NULL)
            OR
            (json_type(body_json, '$.url') IS 'object'
             AND json_type(body_json, '$.url.message') IS 'text'
             AND json_type(body_json, '$.url.url') IS 'text'
             AND json_type(body_json, '$.url.elicitation_id') IS 'text'
             AND json_type(body_json, '$.question') IS NULL)
        )
    ),
    state_kind TEXT NOT NULL CHECK (state_kind IN ('pending', 'answered', 'withdrawn')),
    settled_at INTEGER,
    -- The answer or withdrawal that settled the request, serialized as JSON:
    -- `{ "answered": ... }` or `{ "withdrawn": ... }`, matching state_kind;
    -- null while pending.
    outcome_json TEXT CHECK (outcome_json IS NULL OR (
        json_valid(outcome_json)
        AND json_type(outcome_json) IS 'object'
        AND (
            (state_kind = 'answered'
             AND json_type(outcome_json, '$.answered') IS 'object'
             AND json_type(outcome_json, '$.withdrawn') IS NULL
             AND (
                 json_extract(outcome_json, '$.answered.by') IS 'user'
                 OR (json_type(outcome_json, '$.answered.by') IS 'object'
                     AND json_type(outcome_json, '$.answered.by.agent') IS 'text')
             )
             AND (
                 json_extract(outcome_json, '$.answered.answer') IS 'decline'
                 OR (json_type(outcome_json, '$.answered.answer') IS 'object'
                     AND json_type(outcome_json, '$.answered.answer.accept') IS 'object'
                     AND json_type(outcome_json, '$.answered.answer.accept.fields') IS 'object')
             ))
            OR
            (state_kind = 'withdrawn'
             AND json_type(outcome_json, '$.withdrawn') IS 'object'
             AND json_type(outcome_json, '$.answered') IS NULL
             AND json_type(outcome_json, '$.withdrawn.reason') IS 'text'
             AND COALESCE(json_extract(outcome_json, '$.withdrawn.reason'), '')
                 IN ('cancelled', 'steered', 'harness', 'turn_ended', 'restarted'))
        )
    )),
    FOREIGN KEY (run, thread) REFERENCES runs(id, thread) ON DELETE CASCADE,
    CHECK ((state_kind = 'pending') = (settled_at IS NULL)),
    CHECK ((state_kind = 'pending') = (outcome_json IS NULL))
) STRICT;

CREATE INDEX run_requests_pending ON run_requests(thread, id) WHERE state_kind = 'pending';
CREATE INDEX run_requests_run ON run_requests(run);

-- A request stops waiting once: a withdrawn request is final, nothing
-- returns to pending, and an answered request changes only by being
-- withdrawn. An answer the harness stopped waiting for is withdrawn.
CREATE TRIGGER run_requests_settle_once
BEFORE UPDATE OF state_kind, settled_at, outcome_json ON run_requests
WHEN old.state_kind = 'withdrawn'
  OR (new.state_kind = 'pending' AND old.state_kind <> 'pending')
  OR (old.state_kind = 'answered' AND new.state_kind <> 'withdrawn')
BEGIN
    SELECT RAISE(ABORT, 'a settled request keeps its outcome');
END;

CREATE TABLE entries (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    tool_session TEXT,
    -- The entry, encoded by the server's own storage types. A payload too
    -- large for one page keeps a shortened projection here and its full
    -- encoding in `payload_blob`.
    data TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 0,
    kind TEXT NOT NULL DEFAULT '',
    tool_call TEXT,
    payload_blob TEXT REFERENCES blobs(id),
    payload_bytes INTEGER,
    -- The last ToolPatch identity applied to a tool entry, so replaying a
    -- batch whose acknowledgement was lost skips it.
    last_patch BLOB CHECK (last_patch IS NULL OR length(last_patch) = 16),
    CHECK ((payload_blob IS NULL) = (payload_bytes IS NULL)
       AND (payload_bytes IS NULL OR payload_bytes > 0))
) STRICT;

CREATE INDEX entries_thread ON entries(thread, seq);
CREATE INDEX entries_tool ON entries(thread, tool_session, tool_call, seq DESC)
    WHERE tool_session IS NOT NULL;
CREATE INDEX entries_payload_blob ON entries(payload_blob) WHERE payload_blob IS NOT NULL;
CREATE INDEX entries_thread_turn_starts ON entries(thread, seq)
    WHERE kind IN ('prompt', 'continued', 'resumed', 'task_result');

CREATE VIRTUAL TABLE search_entries USING fts5(text);
CREATE TRIGGER entry_search_delete AFTER DELETE ON entries BEGIN
    DELETE FROM search_entries WHERE rowid = old.rowid;
END;

CREATE TABLE drafts (
    id BLOB NOT NULL UNIQUE REFERENCES threads(id) ON DELETE CASCADE,
    -- The draft's prompt, serialized as JSON (`viz_protocol::Prompt`). Its
    -- attachment references are `blob_refs`.
    prompt_json TEXT NOT NULL CHECK (
        json_valid(prompt_json)
        AND json_type(prompt_json) IS 'object'
        AND json_type(prompt_json, '$.text') IS 'text'
        AND json_type(prompt_json, '$.refs') IS 'array'
    ),
    updated_at INTEGER NOT NULL,
    -- Delete/recreate cannot reuse an acknowledged draft revision.
    revision INTEGER PRIMARY KEY AUTOINCREMENT
) STRICT;

CREATE TABLE blobs (
    id TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

-- Every blob some row still needs, keyed by what owns it. Owners write their
-- references in the same transaction as the rows that name them; deleting an
-- owner removes them, including through a cascading thread delete.
CREATE TABLE blob_refs (
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('entry', 'payload', 'run_input', 'run_artifact', 'outbound', 'draft')),
    owner_id BLOB NOT NULL CHECK (length(owner_id) = 16),
    digest TEXT NOT NULL REFERENCES blobs(id),
    PRIMARY KEY (owner_kind, owner_id, digest)
) STRICT, WITHOUT ROWID;

CREATE INDEX blob_refs_digest ON blob_refs(digest);

CREATE TRIGGER entries_blob_refs_delete AFTER DELETE ON entries BEGIN
    DELETE FROM blob_refs
    WHERE owner_kind IN ('entry', 'payload') AND owner_id = old.id;
END;

CREATE TRIGGER runs_blob_refs_delete AFTER DELETE ON runs BEGIN
    DELETE FROM blob_refs
    WHERE owner_kind IN ('run_input', 'run_artifact') AND owner_id = old.id;
END;

CREATE TRIGGER drafts_blob_refs_delete AFTER DELETE ON drafts BEGIN
    DELETE FROM blob_refs
    WHERE owner_kind = 'draft' AND owner_id = old.id;
END;

-- One keyed launch or send, decided once per caller-scoped key: the digest of
-- what it asked for and what it produced, or a cancellation that fences the
-- key before anything was accepted. The first commit for a key wins, so a
-- retry replays the accepted result and a cancelled key is never accepted. A
-- launch queues a run when it has a prompt; a send always queues one.
-- Receipts outlive the threads and runs they name, and are pruned at 14 days.
CREATE TABLE receipts (
    namespace TEXT NOT NULL,
    key TEXT NOT NULL,
    digest BLOB CHECK (digest IS NULL OR length(digest) = 32),
    command TEXT NOT NULL CHECK (command IN ('launch', 'send', 'cancelled')),
    result_json TEXT NOT NULL CHECK (json_valid(result_json)),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (namespace, key),
    CHECK ((command = 'cancelled') = (digest IS NULL)),
    CHECK ((command = 'cancelled') = (result_json = 'null')),
    CHECK (command <> 'launch' OR (
        json_type(result_json) IS 'object'
        AND json_type(result_json, '$.thread') IS 'text'
        AND (json_type(result_json, '$.run') IS 'text'
             OR json_type(result_json, '$.run') IS 'null')
    )),
    CHECK (command <> 'send' OR (
        json_type(result_json) IS 'object'
        AND json_type(result_json, '$.thread') IS 'text'
        AND json_type(result_json, '$.run') IS 'text'
    ))
) STRICT;

CREATE INDEX receipts_created_at ON receipts(created_at);

CREATE TABLE delegated_runs (
    seq INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    parent BLOB NOT NULL CHECK (length(parent) = 16),
    environment TEXT NOT NULL,
    request_id TEXT,
    title TEXT NOT NULL,
    child BLOB NOT NULL CHECK (length(child) = 16),
    run BLOB CHECK (length(run) = 16),
    started INTEGER NOT NULL DEFAULT 0 CHECK (started IN (0, 1)),
    status TEXT NOT NULL
        CHECK (status IN ('pending', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    stop INTEGER NOT NULL DEFAULT 0 CHECK (stop IN (0, 1)),
    -- What the task asks of its child while it is pending: a spawn with the
    -- new child's launch choices, or a follow-up with just its text. A retry
    -- after a crash relaunches with exactly this, so its receipt digest
    -- matches.
    request_json TEXT CHECK (request_json IS NULL OR (
        status = 'pending'
        AND json_valid(request_json)
        AND json_type(request_json) IS 'object'
        AND json_type(request_json, '$.kind') IS 'text'
        AND json_type(request_json, '$.text') IS 'text'
        AND (
            (started = 0
             AND json_extract(request_json, '$.kind') = 'spawn'
             AND json_type(request_json, '$.placement') IS 'text'
             AND json_extract(request_json, '$.placement')
                 IN ('existing', 'register', 'unattached')
             AND (
                 (json_extract(request_json, '$.placement')
                      IN ('existing', 'register')
                  AND json_type(request_json, '$.project') IS 'text')
                 OR
                 (json_extract(request_json, '$.placement') IS 'unattached'
                  AND (json_type(request_json, '$.project') IS 'null'
                       OR json_type(request_json, '$.project') IS NULL))
             )
             AND (json_type(request_json, '$.worktree') IS NULL
                  OR json_type(request_json, '$.worktree') IS 'null'
                  OR (json_type(request_json, '$.worktree') IS 'text'
                      AND json_extract(request_json, '$.worktree') IS 'local')
                  OR (json_type(request_json, '$.worktree') IS 'object'
                      AND (
                          (json_type(request_json, '$.worktree.new') IS 'object'
                           AND (json_type(request_json, '$.worktree.new.base') IS 'text'
                                OR json_type(request_json, '$.worktree.new.base') IS 'null')
                           AND (json_type(request_json, '$.worktree.new.branch') IS 'text'
                                OR json_type(request_json, '$.worktree.new.branch') IS 'null')
                           AND json_type(request_json, '$.worktree.existing') IS NULL
                           AND json_type(request_json, '$.worktree.local') IS NULL)
                          OR
                          (json_type(request_json, '$.worktree.existing') IS 'object'
                           AND json_type(request_json, '$.worktree.existing.path') IS 'text'
                           AND json_type(request_json, '$.worktree.new') IS NULL
                           AND json_type(request_json, '$.worktree.local') IS NULL)
                      )))
             AND (json_type(request_json, '$.harness') IS NULL
                  OR json_type(request_json, '$.harness') IS 'null'
                  OR json_type(request_json, '$.harness') IS 'text')
             AND (json_type(request_json, '$.model') IS NULL
                  OR json_type(request_json, '$.model') IS 'null'
                  OR json_type(request_json, '$.model') IS 'text')
             AND (json_type(request_json, '$.thinking') IS NULL
                  OR json_type(request_json, '$.thinking') IS 'null'
                  OR json_type(request_json, '$.thinking') IS 'text'))
            OR
            (started = 1
             AND json_extract(request_json, '$.kind') = 'follow_up'
             AND json_type(request_json, '$.placement') IS NULL
             AND json_type(request_json, '$.project') IS NULL
             AND json_type(request_json, '$.worktree') IS NULL
             AND json_type(request_json, '$.harness') IS NULL
             AND json_type(request_json, '$.model') IS NULL
             AND json_type(request_json, '$.thinking') IS NULL)
        )
    )),
    dispatched INTEGER NOT NULL DEFAULT 0 CHECK (dispatched IN (0, 1)),
    -- How the task ended, recorded once it leaves pending and running.
    outcome_json TEXT CHECK (outcome_json IS NULL OR (
        status IN ('completed', 'failed', 'cancelled', 'interrupted')
        AND json_valid(outcome_json)
        AND json_type(outcome_json) IS 'object'
        AND json_extract(outcome_json, '$.status') IS status
    )),
    UNIQUE (parent, request_id),
    CHECK (status <> 'running' OR started = 1),
    CHECK ((status = 'pending') = (request_json IS NOT NULL)),
    CHECK ((status IN ('completed', 'failed', 'cancelled', 'interrupted'))
        = (outcome_json IS NOT NULL))
) STRICT;

CREATE INDEX delegated_runs_child ON delegated_runs(child, seq);
CREATE INDEX delegated_runs_parent ON delegated_runs(parent, seq);


-- A managed checkout no thread binds: one a launch is placing, or one a
-- deleted thread left. Startup removes each; binding its path drops the row.
CREATE TABLE unbound_checkouts (
    thread BLOB PRIMARY KEY CHECK (length(thread) = 16),
    source TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    branch TEXT NOT NULL
) STRICT;

CREATE TRIGGER checkout_bound AFTER INSERT ON threads BEGIN
    DELETE FROM unbound_checkouts WHERE path = NEW.worktree;
END;

CREATE TRIGGER checkout_rebound AFTER UPDATE OF worktree ON threads BEGIN
    DELETE FROM unbound_checkouts WHERE path = NEW.worktree;
END;
