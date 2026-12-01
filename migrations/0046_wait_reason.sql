-- Why a queued ticket has not started: the host is short of memory or disk. NULL when nothing of that kind
-- holds it. The ticket page shows it; before this it was only in the log.
ALTER TABLE tickets ADD COLUMN wait_reason text;
