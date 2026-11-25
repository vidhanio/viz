CREATE TABLE IF NOT EXISTS drafts (
    id BLOB PRIMARY KEY NOT NULL CHECK (length(id) = 16),
    thread BLOB UNIQUE REFERENCES threads(id) ON DELETE CASCADE,
    launch TEXT,
    prompt TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK ((thread IS NULL) <> (launch IS NULL))
) STRICT;

-- #[toasty::breakpoint]
PRAGMA user_version = 19;
