-- Counts a draft's saves, so a client can tell an old prompt from a new one:
-- `updated_at` comes from clients, and two saves in one millisecond share it.
ALTER TABLE drafts ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;
