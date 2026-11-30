-- The token budget of a ticket counts from here: a person who tries a failed ticket again gives it a fresh budget,
-- and tickets already running when the count changed from raw tokens (mostly cheap cached input) to cost-weighted
-- ones start over.
ALTER TABLE tickets ADD COLUMN IF NOT EXISTS tokens_base bigint NOT NULL DEFAULT 0;
UPDATE tickets SET tokens_base = tokens_used WHERE state NOT LIKE 'closed\_%' ESCAPE '\';
