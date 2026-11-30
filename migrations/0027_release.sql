-- The release tag (v1.2.3) that holds a merged change, once there is one, and when it was last looked for.
ALTER TABLE tickets
    ADD COLUMN released_in text,
    ADD COLUMN release_checked_at timestamptz;
