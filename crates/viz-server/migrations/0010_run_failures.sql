-- The harness owns model-request retries. When it gives up, the run settles
-- with what it reported so presentation and admission can act on it: a
-- rate-limited run exposes the provider's reset time for its quota group.
ALTER TABLE runs ADD COLUMN failure_reason TEXT;
ALTER TABLE runs ADD COLUMN failure_certainty TEXT;
ALTER TABLE runs ADD COLUMN retry_at INTEGER;
