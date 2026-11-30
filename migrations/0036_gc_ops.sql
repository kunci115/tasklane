-- Disk cleanup as an issue (docs/design/08-restart-and-disk.md, part D). Expand-only: columns are added, nothing is changed.
-- A pass that finds something to delete can open an issue in the operations repository and wait for an approval
-- bound to the plan hash. `ticket_id` links the pass to that ticket; the extra item columns keep what the executor
-- needs to re-check protection later, so it runs the stored plan and nothing else.
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS ticket_id    bigint REFERENCES tickets(id) ON DELETE SET NULL;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS plan_hash    text;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS level        smallint;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS until_hours  bigint NOT NULL DEFAULT 0;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS issue_repo   text;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS issue_ref    text;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS reported     boolean NOT NULL DEFAULT false; -- the result is on the issue
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS issue_closed boolean NOT NULL DEFAULT false;
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS emergency   boolean NOT NULL DEFAULT false; -- rebuildable items ran at the critical mark without waiting
-- status also takes: awaiting (plan waits for a person), approved, executing, superseded, rejected, expired, refused
CREATE INDEX IF NOT EXISTS gc_runs_ticket_idx ON gc_runs (ticket_id) WHERE ticket_id IS NOT NULL;

ALTER TABLE gc_items ADD COLUMN IF NOT EXISTS image_id   text NOT NULL DEFAULT '';
ALTER TABLE gc_items ADD COLUMN IF NOT EXISTS tags       jsonb NOT NULL DEFAULT '[]';
ALTER TABLE gc_items ADD COLUMN IF NOT EXISTS keep_bytes bigint NOT NULL DEFAULT 0;
