-- Which app a ticket was reported from (the platform name in the signed token of the report button). A platform's
-- reports are counted for its daily limit and listed for the app through this index, not by reading every ticket.
ALTER TABLE tickets ADD COLUMN reporter_platform text;
CREATE INDEX tickets_platform_idx ON tickets (reporter_platform, created_at) WHERE reporter_platform IS NOT NULL;
