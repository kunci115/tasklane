-- The disk cleaner: one row per pass, one row per thing a pass planned to delete.
-- A pass first writes its plan (status 'planned'); the executor then marks each item
-- deleted, skipped (it became protected, or could not be checked) or failed.
CREATE TABLE IF NOT EXISTS gc_runs (
  id            bigserial PRIMARY KEY,
  started_at    timestamptz NOT NULL DEFAULT now(),
  finished_at   timestamptz,
  mode          text NOT NULL,                 -- dry | on (the setting when the pass ran)
  scope         text NOT NULL,                 -- safe | all
  trigger       text NOT NULL,                 -- hourly | watermark | manual
  actor         text NOT NULL DEFAULT 'gc',
  state         text NOT NULL DEFAULT 'ok',    -- ok | soft | hard | critical when the pass started
  executed      boolean NOT NULL DEFAULT false,
  status        text NOT NULL DEFAULT 'running', -- running | planned | done | partial | failed
  free_before   bigint,
  free_after    bigint,
  planned_count integer NOT NULL DEFAULT 0,
  planned_bytes bigint NOT NULL DEFAULT 0,
  deleted_count integer NOT NULL DEFAULT 0,
  deleted_bytes bigint NOT NULL DEFAULT 0,
  skipped_count integer NOT NULL DEFAULT 0,
  failed_count  integer NOT NULL DEFAULT 0,
  report        jsonb NOT NULL DEFAULT '{}',
  error         text
);
CREATE INDEX IF NOT EXISTS gc_runs_started_idx ON gc_runs (started_at DESC);

CREATE TABLE IF NOT EXISTS gc_items (
  id          bigserial PRIMARY KEY,
  run_id      bigint NOT NULL REFERENCES gc_runs(id) ON DELETE CASCADE,
  ord         integer NOT NULL,
  class       text NOT NULL CHECK (class IN ('image', 'build_cache', 'volume')),
  ref         text NOT NULL,
  bytes       bigint NOT NULL DEFAULT 0,       -- planned (an upper bound for images)
  freed       bigint NOT NULL DEFAULT 0,       -- what the delete reported or was estimated to free
  reason      text NOT NULL,
  status      text NOT NULL DEFAULT 'planned' CHECK (status IN ('planned', 'deleted', 'skipped', 'failed')),
  error       text,
  created_at  timestamptz NOT NULL DEFAULT now(),
  finished_at timestamptz
);
CREATE INDEX IF NOT EXISTS gc_items_run_idx ON gc_items (run_id, ord);
