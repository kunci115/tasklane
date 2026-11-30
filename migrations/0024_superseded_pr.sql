-- A pull request that newer work on the same ticket replaces. It is set when a person retries a
-- failed ticket after the repository's target branch or branch name pattern changed (the work
-- starts again on a new branch), and cleared once the new pull request is open and the old one closed.
ALTER TABLE tickets ADD COLUMN superseded_pr text;
