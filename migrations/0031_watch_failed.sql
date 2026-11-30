-- When a failed ticket's pull request was last looked at, to see whether a person fixed it.
ALTER TABLE tickets ADD COLUMN IF NOT EXISTS watch_checked_at timestamptz;
