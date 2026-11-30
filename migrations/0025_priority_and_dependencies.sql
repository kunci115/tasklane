-- Which ticket goes first, and which tickets one waits for.
-- priority: 0 to 100, set by rules at triage (see tasklane_core::order); a person's override wins.
-- depends_on: the issue numbers the ticket's text says it waits for.
-- blocked_by: the ones among them that are not finished yet, as of the last check (shown on the ticket).
ALTER TABLE tickets
    ADD COLUMN priority smallint NOT NULL DEFAULT 50 CHECK (priority BETWEEN 0 AND 100),
    ADD COLUMN priority_override smallint CHECK (priority_override BETWEEN 0 AND 100),
    ADD COLUMN priority_reasons jsonb NOT NULL DEFAULT '[]',
    ADD COLUMN depends_on jsonb NOT NULL DEFAULT '[]',
    ADD COLUMN blocked_by jsonb NOT NULL DEFAULT '[]';

-- A job takes its ticket's priority when it is made (unless the code gave it one), and the jobs
-- still waiting follow when the priority of the ticket changes.
CREATE FUNCTION job_takes_ticket_priority() RETURNS trigger AS $$
BEGIN
    IF NEW.priority = 0 THEN
        SELECT COALESCE(priority_override, priority) INTO NEW.priority FROM tickets WHERE id = NEW.ticket_id;
        NEW.priority := COALESCE(NEW.priority, 50);
    END IF;
    RETURN NEW;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER jobs_take_ticket_priority BEFORE INSERT ON jobs
    FOR EACH ROW EXECUTE FUNCTION job_takes_ticket_priority();

CREATE FUNCTION waiting_jobs_follow_ticket_priority() RETURNS trigger AS $$
BEGIN
    UPDATE jobs SET priority = COALESCE(NEW.priority_override, NEW.priority)
     WHERE ticket_id = NEW.id AND status = 'queued';
    RETURN NULL;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER tickets_priority_moves_waiting_jobs
    AFTER UPDATE OF priority, priority_override ON tickets
    FOR EACH ROW
    WHEN (OLD.priority IS DISTINCT FROM NEW.priority OR OLD.priority_override IS DISTINCT FROM NEW.priority_override)
    EXECUTE FUNCTION waiting_jobs_follow_ticket_priority();
