-- A person pushed to the ticket's branch by hand. Their work is on it, so nothing tasklane cleans up
-- afterwards may remove it.
ALTER TABLE tickets ADD COLUMN IF NOT EXISTS person_pushed boolean NOT NULL DEFAULT false;
