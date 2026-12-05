-- Pill labels no longer carry their editor sigil (`@`, `&`, `^`, `$`): a
-- prompt stores the referenced name, and editors add the sigil themselves.
-- A reference link's label escapes every ASCII punctuation character, so a
-- stored label that starts with a sigil starts `[\<sigil>`, written `[\\`
-- inside the JSON text.
UPDATE entries
SET data = replace(replace(replace(replace(data,
    '[\\@', '['), '[\\&', '['), '[\\^', '['), '[\\$', '[')
WHERE kind = 'prompt';

UPDATE runs
SET prompt = replace(replace(replace(replace(prompt,
    '[\\@', '['), '[\\&', '['), '[\\^', '['), '[\\$', '[');

UPDATE drafts
SET prompt = replace(replace(replace(replace(prompt,
    '[\\@', '['), '[\\&', '['), '[\\^', '['), '[\\$', '[');
