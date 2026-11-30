-- One comment per ticket on the source is the ticket's live status: written once and then edited in place, because an
-- edit notifies nobody while every new comment is an email to everyone who watches the issue.
-- `status_ref` is the comment's id on the source, `status_hash` a hash of the text last written (a round that changes
-- nothing makes no call), `status_at` the `updated_at` of the ticket that text was worked out from (a ticket whose
-- `updated_at` is later has news). docs/design/10-quiet-notifications.md.
ALTER TABLE tickets ADD COLUMN status_ref text;
ALTER TABLE tickets ADD COLUMN status_hash text;
ALTER TABLE tickets ADD COLUMN status_at timestamptz;

-- The sweep that keeps the comments up to date looks only at tickets that changed lately: an index on `updated_at`,
-- for the tickets that have a status comment, makes that O(log n + changed) instead of a pass over every ticket.
CREATE INDEX tickets_status_idx ON tickets (updated_at) WHERE status_ref IS NOT NULL;

-- A ticket's newest events, newest first, in O(log n + k): the status comment shows the last few steps.
CREATE INDEX audit_ticket_recent_idx ON audit_events (ticket_id, id DESC) WHERE ticket_id IS NOT NULL;

-- The chat bridge finds who approved a ticket that has just ended, to tell them how it went.
CREATE INDEX approvals_ticket_idx ON approvals (ticket_id);
