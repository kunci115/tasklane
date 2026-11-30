-- The steward (docs/design/08-restart-and-disk.md, part D, steps D3 and D4). Expand-only: columns and tables are added.
-- A cleanup plan that needs a person is read by the steward before anyone is told about the approval; its answer
-- is stored on the pass. 'pending' hides the approval for a few minutes (see `steward::pending_sql`), 'done' and
-- 'unavailable' (no answer, the approval goes on without one) release it.
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS steward_status         text;        -- pending | done | unavailable | NULL (not asked)
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS steward_at             timestamptz; -- when the review started
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS steward_recommendation text;        -- approve | hold | change, after the fixed rules
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS steward_result         jsonb;       -- the answer, the facts it was given and any rule that raised it
ALTER TABLE gc_runs ADD COLUMN IF NOT EXISTS steward_note           text;        -- why no review was available

-- Model runs of the steward belong to no job. Nothing reads a run without joining its job, so a run may have none.
ALTER TABLE runs ALTER COLUMN job_id DROP NOT NULL;

-- One operations report issue per day.
CREATE TABLE IF NOT EXISTS ops_reports (
  day             date PRIMARY KEY,
  repo            text,
  issue_ref       text,
  closed          boolean NOT NULL DEFAULT false,   -- the next day's pass closed this one
  attempts        integer NOT NULL DEFAULT 0,
  last_attempt_at timestamptz,
  last_error      text,
  close_attempt_at timestamptz,                     -- the last try to close this issue
  facts           jsonb,
  result          jsonb,
  created_at      timestamptz NOT NULL DEFAULT now()
);

-- A follow-up issue for something the steward flagged, by a stable key. The key is the only thing that ties the
-- same problem on two days together: while its issue is open no second one is made.
CREATE TABLE IF NOT EXISTS ops_followups (
  key        text PRIMARY KEY,
  repo       text NOT NULL,
  issue_ref  text NOT NULL,
  day        date NOT NULL,
  opened_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ops_followups_day_idx ON ops_followups (day);
