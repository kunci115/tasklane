-- A run points at its job, and housekeeping deletes finished jobs after 30 days. The constraint had no ON DELETE
-- action, so the first job older than that which had a run made the delete fail, and the statements after it (old
-- console sessions, chat hints) were never reached: the first one would have been hit about a month after the first
-- run. A run is history that outlives its job (the tokens by role count it), so it keeps its row and loses the link.
ALTER TABLE runs DROP CONSTRAINT IF EXISTS runs_job_id_fkey;
ALTER TABLE runs ADD CONSTRAINT runs_job_id_fkey FOREIGN KEY (job_id) REFERENCES jobs(id) ON DELETE SET NULL;
-- The Health page and /metrics read the runs of the last 24 hours.
CREATE INDEX IF NOT EXISTS runs_started_idx ON runs (started_at);
