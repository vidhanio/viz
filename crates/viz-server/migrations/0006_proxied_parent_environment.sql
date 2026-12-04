-- `parent_environment` names the peer that delegated a thread, whose parent
-- lives on that peer. A user proxied through a peer was mistaken for one, so
-- their launches recorded their own environment. A delegated thread always
-- names a parent that is not here; clear the value everywhere else.
UPDATE threads
SET parent_environment = NULL
WHERE parent_environment IS NOT NULL
  AND (
    parent IS NULL
    OR EXISTS (SELECT 1 FROM threads AS p WHERE p.id = threads.parent)
  );
