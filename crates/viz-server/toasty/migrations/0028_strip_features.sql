DROP TABLE project_access;

-- #[toasty::breakpoint]

DELETE FROM run_requests WHERE json_extract(body, '$.type') = 'permission';

-- #[toasty::breakpoint]

UPDATE projects
SET settings = json_remove(settings, '$.pinned', '$.autoSettle')
WHERE json_extract(settings, '$.pinned') IS NOT NULL
   OR json_extract(settings, '$.autoSettle') IS NOT NULL;

-- #[toasty::breakpoint]

UPDATE drafts
SET launch = json_remove(launch, '$.access')
WHERE launch IS NOT NULL AND json_extract(launch, '$.access') IS NOT NULL;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN access;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN snoozed_until;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN kept;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN auto_settle;

-- #[toasty::breakpoint]

ALTER TABLE threads DROP COLUMN settled_by;
