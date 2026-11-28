ALTER TABLE entries ADD COLUMN kind TEXT NOT NULL DEFAULT '';

-- #[toasty::breakpoint]

ALTER TABLE entries ADD COLUMN tool_call TEXT;

-- #[toasty::breakpoint]

UPDATE entries
SET kind = json_extract(data, '$.kind'),
    tool_call = CASE WHEN tool_session IS NOT NULL THEN json_extract(data, '$.data.body.data.id') END;

-- #[toasty::breakpoint]

DROP INDEX entries_tool;

-- #[toasty::breakpoint]

CREATE INDEX entries_tool ON entries(thread, tool_session, tool_call, id DESC)
    WHERE tool_session IS NOT NULL;

-- #[toasty::breakpoint]

DROP INDEX entries_thread_visible;

-- #[toasty::breakpoint]

CREATE INDEX entries_thread_visible ON entries(thread, id) WHERE kind != 'tool_update';

-- #[toasty::breakpoint]

DROP INDEX entries_thread_turn_starts;

-- #[toasty::breakpoint]

CREATE INDEX entries_thread_turn_starts ON entries(thread, id) WHERE kind IN ('prompt', 'continued');
