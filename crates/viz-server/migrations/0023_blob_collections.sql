-- A digest cannot be staged while its previous file is being unlinked.
CREATE TABLE blob_collections (
    id TEXT PRIMARY KEY NOT NULL
) STRICT;
