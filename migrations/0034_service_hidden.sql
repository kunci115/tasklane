-- A repository a person chose to keep out of the Repositories list. Unlike `archived` it is
-- never touched by the sync, and the repository keeps working as before.
ALTER TABLE services ADD COLUMN IF NOT EXISTS hidden boolean NOT NULL DEFAULT false;
