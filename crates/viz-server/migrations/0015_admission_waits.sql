-- The quota group an attempt occupies, fixed when it starts. Settling or
-- restarting a run does not resolve its harness and model again.
ALTER TABLE runs ADD COLUMN quota_group TEXT;

-- The group a queued thread is waiting on, and its place in that group.
-- ThreadState.capacity reads these; admission writes them only when they
-- change. The transaction that starts the run or empties its pending queue
-- clears them.
ALTER TABLE threads ADD COLUMN capacity_group TEXT;
ALTER TABLE threads ADD COLUMN capacity_position INTEGER;

CREATE INDEX runs_running_quota_group ON runs (quota_group) WHERE status = 'running';
CREATE INDEX threads_capacity_group ON threads (capacity_group, capacity_position)
WHERE capacity_group IS NOT NULL;
