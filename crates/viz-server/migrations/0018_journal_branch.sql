-- A checkout's branch is read from Git when its project or thread is
-- projected, so a HEAD change needs no journal key of its own.
DROP TRIGGER changes_checkout_insert;
DROP TRIGGER changes_checkout_update;
DELETE FROM change_keys WHERE kind = 'head';
