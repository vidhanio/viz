-- A rendered image preview is derived from an immutable source (an attachment
-- blob or a file at one revision) and a clamped dimension. Keying it by those
-- facts lets every chunk after the first read a stored blob instead of
-- re-reading and decoding the source. File previews are bounded by age because
-- a revision stops being requested once the file changes; attachment previews
-- go with their source blob through the foreign key.
CREATE TABLE previews (
    source_blob TEXT REFERENCES blobs(id) ON DELETE CASCADE,
    source_file TEXT,
    revision INTEGER NOT NULL,
    max_px INTEGER NOT NULL,
    blob TEXT NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
    mime TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    CHECK ((source_blob IS NULL) <> (source_file IS NULL)),
    UNIQUE (source_blob, revision, max_px),
    UNIQUE (source_file, revision, max_px)
) STRICT;
CREATE INDEX previews_blob ON previews(blob);

INSERT INTO previews (source_blob, source_file, revision, max_px, blob, mime, created_at)
SELECT id, NULL, 0, 1024, preview, preview_mime, created_at
FROM blobs
WHERE preview IS NOT NULL
  AND preview_mime IS NOT NULL
  AND preview_mime <> 'original';

DROP INDEX blobs_preview;
ALTER TABLE blobs DROP COLUMN preview;
ALTER TABLE blobs DROP COLUMN preview_mime;
