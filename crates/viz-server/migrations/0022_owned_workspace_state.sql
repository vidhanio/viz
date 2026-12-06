ALTER TABLE harness_catalogs ADD COLUMN failed_at INTEGER;

CREATE TABLE blob_stages (
    id TEXT PRIMARY KEY NOT NULL,
    blob TEXT,
    created_at INTEGER NOT NULL,
    principal TEXT,
    ready INTEGER NOT NULL DEFAULT 0 CHECK (ready = 0 OR (ready = 1 AND blob IS NOT NULL AND principal IS NOT NULL))
) STRICT;
CREATE INDEX blob_stages_blob ON blob_stages(blob);
CREATE UNIQUE INDEX blob_stages_client ON blob_stages(blob, principal) WHERE ready = 1;

CREATE TABLE scratch_stages (
    path TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE checkouts (
    path TEXT PRIMARY KEY NOT NULL,
    is_git INTEGER NOT NULL CHECK (is_git IN (0, 1)),
    branch TEXT,
    CHECK (is_git OR branch IS NULL)
) STRICT;

CREATE TRIGGER changes_checkout_insert AFTER INSERT ON checkouts BEGIN
    INSERT OR IGNORE INTO change_keys SELECT 'project', path FROM projects WHERE path = new.path;
    INSERT OR IGNORE INTO change_keys SELECT 'thread', id FROM threads WHERE worktree = new.path;
END;
CREATE TRIGGER changes_checkout_update AFTER UPDATE ON checkouts BEGIN
    INSERT OR IGNORE INTO change_keys SELECT 'project', path FROM projects WHERE path = new.path;
    INSERT OR IGNORE INTO change_keys SELECT 'thread', id FROM threads WHERE worktree = new.path;
END;

CREATE VIEW checkout_paths AS
    SELECT path FROM projects
    UNION SELECT worktree FROM threads WHERE worktree IS NOT NULL;

CREATE TRIGGER checkout_paths_project_insert AFTER INSERT ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_project_delete AFTER DELETE ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_thread_insert AFTER INSERT ON threads WHEN new.worktree IS NOT NULL BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_thread_update AFTER UPDATE OF worktree ON threads
WHEN new.worktree IS NOT old.worktree BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
CREATE TRIGGER checkout_paths_thread_delete AFTER DELETE ON threads WHEN old.worktree IS NOT NULL BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('checkout_paths', 0);
END;
