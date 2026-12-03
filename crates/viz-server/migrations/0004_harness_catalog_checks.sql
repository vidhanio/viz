-- Harness availability is no longer tracked; only when each catalog was last
-- refreshed matters.
ALTER TABLE harness_catalogs ADD COLUMN checked_at INTEGER;
UPDATE harness_catalogs
SET checked_at = (SELECT checked_at FROM harness_status WHERE name = harness_catalogs.name);
DROP TABLE harness_status;
