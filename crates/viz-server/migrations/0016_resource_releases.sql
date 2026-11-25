CREATE TABLE blob_releases (
    id TEXT PRIMARY KEY
) WITHOUT ROWID;

CREATE TABLE worktree_releases (
    path TEXT PRIMARY KEY,
    token TEXT NOT NULL
) WITHOUT ROWID;
