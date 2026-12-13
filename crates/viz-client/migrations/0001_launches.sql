CREATE TABLE launch_drafts (
    environment TEXT NOT NULL,
    draft TEXT NOT NULL,
    settings TEXT NOT NULL CHECK (json_valid(settings)),
    prompt BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER PRIMARY KEY AUTOINCREMENT,
    UNIQUE (environment, draft)
) STRICT;

CREATE TABLE pending_submissions (
    environment TEXT NOT NULL,
    draft TEXT NOT NULL,
    submission BLOB NOT NULL,
    PRIMARY KEY (environment, draft),
    FOREIGN KEY (environment, draft) REFERENCES launch_drafts(environment, draft) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
