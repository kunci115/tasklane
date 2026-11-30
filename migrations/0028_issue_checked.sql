-- When the ticket source was last asked whether a live ticket's issue is still open.
ALTER TABLE tickets ADD COLUMN IF NOT EXISTS issue_checked_at timestamptz;
