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
