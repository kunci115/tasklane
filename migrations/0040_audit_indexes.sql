-- The audit log was indexed by time only. Whatever asked about one ticket's events (the ticket page, the
-- first-try numbers in /metrics, the Results card) read the whole table once per ticket: O(tickets x events).
-- With these two indexes a ticket's events are found in O(log n + k), and a count of one kind of event in
-- O(log n + k) instead of a scan of everything.
CREATE INDEX audit_ticket_idx ON audit_events (ticket_id, action) WHERE ticket_id IS NOT NULL;
CREATE INDEX audit_action_idx ON audit_events (action, at);
