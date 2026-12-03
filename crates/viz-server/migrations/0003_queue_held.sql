-- An interrupt holds the thread's queued user inputs until the next input,
-- which runs merged with them.
ALTER TABLE threads ADD COLUMN queue_held INTEGER NOT NULL DEFAULT 0
    CHECK (queue_held IN (0, 1));
