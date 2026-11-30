-- What an ended ticket left on the ticket source (its pull request and branch) is taken away once;
-- when, and how often it was tried.
ALTER TABLE tickets
    ADD COLUMN IF NOT EXISTS cleaned_at timestamptz,
    ADD COLUMN IF NOT EXISTS cleanup_tried_at timestamptz,
    ADD COLUMN IF NOT EXISTS cleanup_tries smallint NOT NULL DEFAULT 0;
