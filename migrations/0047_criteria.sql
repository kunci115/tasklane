-- Acceptance criteria: checkable statements the triage agent writes into the plan. They are part of the plan
-- text that the approver sees and that plan_hash covers; this column keeps them as a list for the reviewer,
-- who answers for each one. An empty list means the ticket has none (older tickets, or a trivial change).
ALTER TABLE tickets ADD COLUMN criteria jsonb NOT NULL DEFAULT '[]'::jsonb;
