ALTER TABLE runs ADD COLUMN resume INTEGER NOT NULL DEFAULT 0 CHECK (resume IN (0, 1));

-- #[toasty::breakpoint]

UPDATE threads
SET session = json_set(session, '$.handoff.session', NULL)
WHERE json_extract(session, '$.handoff.kind') = 'forked'
  AND json_type(session, '$.handoff.session') = 'text';

-- #[toasty::breakpoint]

CREATE INDEX task_wakes_run ON task_wakes(thread, run) WHERE run IS NOT NULL;
