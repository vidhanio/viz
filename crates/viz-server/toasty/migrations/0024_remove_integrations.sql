UPDATE drafts
SET prompt = json_set(prompt, '$.refs', json((
    SELECT json_group_array(json(reference))
    FROM (
        SELECT CASE WHEN value ->> 'type' = 'github' THEN json_object(
            'type', 'link',
            'uri', value ->> '$.item.url',
            'name', value ->> '$.item.title',
            'title', value ->> '$.item.title'
        ) ELSE value END AS reference
        FROM json_each(prompt, '$.refs')
        ORDER BY key
    )
)))
WHERE EXISTS (
    SELECT 1 FROM json_each(prompt, '$.refs') WHERE value ->> 'type' = 'github'
);

-- #[toasty::breakpoint]

UPDATE runs
SET prompt = json_set(prompt, '$.refs', json((
    SELECT json_group_array(json(reference))
    FROM (
        SELECT CASE WHEN value ->> 'type' = 'github' THEN json_object(
            'type', 'link',
            'uri', value ->> '$.item.url',
            'name', value ->> '$.item.title',
            'title', value ->> '$.item.title'
        ) ELSE value END AS reference
        FROM json_each(prompt, '$.refs')
        ORDER BY key
    )
)))
WHERE EXISTS (
    SELECT 1 FROM json_each(prompt, '$.refs') WHERE value ->> 'type' = 'github'
);

-- #[toasty::breakpoint]

UPDATE fork_requests
SET prompt = json_set(prompt, '$.refs', json((
    SELECT json_group_array(json(reference))
    FROM (
        SELECT CASE WHEN value ->> 'type' = 'github' THEN json_object(
            'type', 'link',
            'uri', value ->> '$.item.url',
            'name', value ->> '$.item.title',
            'title', value ->> '$.item.title'
        ) ELSE value END AS reference
        FROM json_each(prompt, '$.refs')
        ORDER BY key
    )
)))
WHERE EXISTS (
    SELECT 1 FROM json_each(prompt, '$.refs') WHERE value ->> 'type' = 'github'
);

-- #[toasty::breakpoint]

UPDATE entries
SET data = json_set(data, '$.data.prompt.refs', json((
    SELECT json_group_array(json(reference))
    FROM (
        SELECT CASE WHEN value ->> 'type' = 'github' THEN json_object(
            'type', 'link',
            'uri', value ->> '$.item.url',
            'name', value ->> '$.item.title',
            'title', value ->> '$.item.title'
        ) ELSE value END AS reference
        FROM json_each(data, '$.data.prompt.refs')
        ORDER BY key
    )
))), rev = rev + 1
WHERE kind = 'prompt' AND payload_blob IS NULL AND EXISTS (
    SELECT 1 FROM json_each(data, '$.data.prompt.refs') WHERE value ->> 'type' = 'github'
);

-- #[toasty::breakpoint]

DROP TABLE thread_pulls;

-- #[toasty::breakpoint]

DROP TABLE run_checkpoints;

-- #[toasty::breakpoint]

DROP TABLE checkpoint_releases;

-- #[toasty::breakpoint]

ALTER TABLE threads ADD COLUMN settlement_reason TEXT CHECK (settlement_reason IN ('user', 'inactivity'));

-- #[toasty::breakpoint]

UPDATE threads SET settlement_reason = CASE settled_by WHEN 'pull_request' THEN 'inactivity' ELSE settled_by END
WHERE settled_by IS NOT NULL;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN settled_by;

-- #[toasty::breakpoint]

ALTER TABLE threads RENAME COLUMN settlement_reason TO settled_by;

-- #[toasty::breakpoint]

UPDATE projects SET settings = json_remove(settings, '$.icon')
WHERE json_extract(settings, '$.icon.kind') IN ('ownerAvatar', 'uploaded');

-- #[toasty::breakpoint]

ALTER TABLE projects DROP COLUMN icon_blob;

-- #[toasty::breakpoint]

ALTER TABLE projects DROP COLUMN icon_mime;

-- #[toasty::breakpoint]

ALTER TABLE projects DROP COLUMN icon_fetched_at;

-- #[toasty::breakpoint]

ALTER TABLE projects DROP COLUMN icon_mode;
