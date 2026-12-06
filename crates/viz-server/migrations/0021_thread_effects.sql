-- A queued input remembers which running attempt it steered, even if the
-- user later removes the input from the queue.
ALTER TABLE runs ADD COLUMN steers BLOB CHECK (length(steers) = 16);
CREATE INDEX runs_steers ON runs(steers) WHERE steers IS NOT NULL;

-- NULL token reserves the checkout while its instance is being marked.
-- Only a marked instance may be removed after a restart.
CREATE TABLE worktree_removals (
    path TEXT PRIMARY KEY,
    token TEXT,
    force INTEGER NOT NULL DEFAULT 0 CHECK (force IN (0, 1))
) STRICT;
INSERT INTO worktree_removals (path, token) SELECT path, token FROM worktree_releases;
DROP TABLE worktree_releases;
