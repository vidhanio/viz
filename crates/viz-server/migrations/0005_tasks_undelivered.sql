-- Task outcomes are no longer pushed into the parent thread: a parent reads
-- them by waiting on or listing its tasks, so a task is done when it settles.
DROP INDEX tasks_undelivered;
ALTER TABLE tasks DROP COLUMN delivered;
