-- Personal tokens for a developer's own AI tool (docs/design/15-mcp-for-developers.md). A token acts as one person,
-- with that person's role. Only its SHA-256 is kept; the last four characters are kept in the clear to tell a
-- person's tokens apart. Removing the person removes their tokens.
CREATE TABLE api_tokens (
  id            bigserial PRIMARY KEY,
  principal_id  bigint NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
  token_hash    text NOT NULL UNIQUE,
  hint          text NOT NULL,
  label         text NOT NULL DEFAULT '',
  created_at    timestamptz NOT NULL DEFAULT now(),
  last_used_at  timestamptz
);
CREATE INDEX api_tokens_principal_idx ON api_tokens (principal_id);
