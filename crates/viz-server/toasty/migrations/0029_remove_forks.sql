DROP TABLE fork_requests;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN forked_from;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN forked_at;

-- #[toasty::breakpoint]

UPDATE threads
SET session = json_set(session, '$.handoff', json_object('kind', 'reopened'))
WHERE json_extract(session, '$.handoff.kind') = 'forked';
