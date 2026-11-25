ALTER TABLE entries ADD COLUMN payload_blob TEXT REFERENCES blobs(id);

-- #[toasty::breakpoint]

ALTER TABLE entries ADD COLUMN payload_bytes INTEGER
    CHECK ((payload_blob IS NULL) = (payload_bytes IS NULL)
       AND (payload_bytes IS NULL OR payload_bytes > 0));

-- #[toasty::breakpoint]

CREATE INDEX entries_payload_blob ON entries(payload_blob) WHERE payload_blob IS NOT NULL;

-- #[toasty::breakpoint]

CREATE INDEX entries_inline_large ON entries(seq)
    WHERE payload_blob IS NULL AND length(CAST(data AS BLOB)) > 65536;
