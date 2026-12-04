-- The writer drains these keys into the journal before committing. Triggers
-- also cover cascades, recovery writes, and updates originating outside RPCs.
CREATE TABLE change_keys (
    kind TEXT NOT NULL,
    key ANY NOT NULL,
    PRIMARY KEY (kind, key)
) STRICT, WITHOUT ROWID;

CREATE TABLE changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread BLOB,
    payload TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    total_bytes INTEGER NOT NULL
) STRICT;

CREATE INDEX changes_scope ON changes(thread, seq);
CREATE INDEX changes_size ON changes(total_bytes);

-- Link status is reset when a daemon starts, before any workspace snapshot.
CREATE TABLE change_links (environment TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TRIGGER changes_projects_insert AFTER INSERT ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('project', new.path);
END;

CREATE TRIGGER changes_projects_update AFTER UPDATE ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('project', new.path);
END;

CREATE TRIGGER changes_projects_delete AFTER DELETE ON projects BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('project', old.path);
END;

CREATE TRIGGER changes_threads_insert AFTER INSERT ON threads BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.id);
END;

CREATE TRIGGER changes_threads_update AFTER UPDATE ON threads BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.id);
END;

CREATE TRIGGER changes_threads_delete AFTER DELETE ON threads BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.id);
    INSERT OR IGNORE INTO change_keys SELECT 'child', child FROM delegated_runs WHERE parent = old.id;
END;

CREATE TRIGGER changes_drafts_insert AFTER INSERT ON drafts BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('draft', new.id);
END;

CREATE TRIGGER changes_drafts_update AFTER UPDATE ON drafts BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('draft', new.id);
END;

CREATE TRIGGER changes_drafts_delete AFTER DELETE ON drafts BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('draft', old.id);
END;

CREATE TRIGGER changes_delegated_runs_insert AFTER INSERT ON delegated_runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('child', new.child);
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.parent);
END;

CREATE TRIGGER changes_delegated_runs_update AFTER UPDATE ON delegated_runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('child', old.child);
    INSERT OR IGNORE INTO change_keys VALUES ('child', new.child);
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.parent);
END;

CREATE TRIGGER changes_delegated_runs_delete AFTER DELETE ON delegated_runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('child', old.child);
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.parent);
END;

CREATE TRIGGER changes_runs_insert AFTER INSERT ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;

CREATE TRIGGER changes_runs_update AFTER UPDATE ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;

CREATE TRIGGER changes_runs_delete AFTER DELETE ON runs BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.thread);
END;

CREATE TRIGGER changes_run_requests_insert AFTER INSERT ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('state', new.thread);
END;

CREATE TRIGGER changes_run_requests_update AFTER UPDATE ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('state', new.thread);
END;

CREATE TRIGGER changes_run_requests_delete AFTER DELETE ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('state', old.thread);
END;

CREATE TRIGGER changes_entries_insert AFTER INSERT ON entries WHEN new.kind <> 'tool_update' BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('entry', new.id);
END;

CREATE TRIGGER changes_entries_update AFTER UPDATE ON entries WHEN new.kind <> 'tool_update' BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('entry', new.id);
END;

CREATE TRIGGER changes_checkout_insert AFTER INSERT ON threads
WHEN new.worktree IS NOT NULL BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('head', new.worktree);
END;
CREATE TRIGGER changes_checkout_update AFTER UPDATE OF worktree ON threads
WHEN new.worktree IS NOT old.worktree AND new.worktree IS NOT NULL BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('head', new.worktree);
END;
