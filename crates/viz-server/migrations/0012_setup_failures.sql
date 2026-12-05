-- Why a thread's ACP session could not be opened, as structured JSON
-- (`SetupFailure`). Before this column the database recorded only a boolean;
-- those failures keep their meaning with an unknown reason.
ALTER TABLE threads ADD COLUMN setup_failure TEXT;
UPDATE threads
SET setup_failure = '{"reason":"unknown","detail":"an earlier viz version recorded that setup failed without a reason"}'
WHERE setup_failed = 1;
ALTER TABLE threads DROP COLUMN setup_failed;
