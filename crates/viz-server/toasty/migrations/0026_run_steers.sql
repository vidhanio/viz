ALTER TABLE runs ADD COLUMN steered_from BLOB CHECK (length(steered_from) = 16);

-- #[toasty::breakpoint]

CREATE INDEX runs_steered ON runs(thread, steered_from) WHERE steered_from IS NOT NULL;
