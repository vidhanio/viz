DROP TRIGGER changes_run_requests_insert;
DROP TRIGGER changes_run_requests_update;
DROP TRIGGER changes_run_requests_delete;

CREATE TRIGGER changes_run_requests_insert AFTER INSERT ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;

CREATE TRIGGER changes_run_requests_update AFTER UPDATE ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', new.thread);
END;

CREATE TRIGGER changes_run_requests_delete AFTER DELETE ON run_requests BEGIN
    INSERT OR IGNORE INTO change_keys VALUES ('thread', old.thread);
END;
