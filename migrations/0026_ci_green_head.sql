-- The commit CI last passed on. Review now comes before CI, so "reviewed" no longer says CI passed:
-- a commit is merged only when both reviewed_head and ci_green_head are that commit.
ALTER TABLE tickets ADD COLUMN ci_green_head text;
-- work reviewed under the old order had passed CI before it was reviewed
UPDATE tickets SET ci_green_head = reviewed_head WHERE reviewed_head IS NOT NULL;
