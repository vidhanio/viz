-- End entries written before structured failures carried only errorKind.
-- Preserve their visible classification after the field was removed.
UPDATE runs
SET failure_reason = CASE (
        SELECT json_extract(entries.data, '$.data.errorKind')
        FROM entries
        WHERE entries.id = runs.end_entry
    )
    WHEN 'usage_limit' THEN 'rate_limited'
    WHEN 'auth' THEN 'auth'
    END,
    failure_certainty = 'possibly_executed'
WHERE runs.status = 'failed'
  AND runs.failure_reason IS NULL
  AND EXISTS (
      SELECT 1
      FROM entries
      WHERE entries.id = runs.end_entry
        AND json_extract(entries.data, '$.data.errorKind') IN ('usage_limit', 'auth')
  );

UPDATE entries
SET data = json_remove(
        json_set(
            data,
            '$.data.failure',
            json('{"reason":"rate_limited","certainty":"possibly_executed"}')
        ),
        '$.data.errorKind'
    )
WHERE kind = 'run'
  AND json_extract(data, '$.data.errorKind') = 'usage_limit';

UPDATE entries
SET data = json_remove(
        json_set(
            data,
            '$.data.failure',
            json('{"reason":"auth","certainty":"possibly_executed"}')
        ),
        '$.data.errorKind'
    )
WHERE kind = 'run'
  AND json_extract(data, '$.data.errorKind') = 'auth';
