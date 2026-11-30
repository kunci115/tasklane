-- Repository environments (docs/design/09-repository-environments.md): the image a repository's
-- developer runs in, with the runtime and dependencies its tests need. Off until a person turns it on.
CREATE TABLE repo_envs (
  service_id   bigint PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
  enabled      boolean NOT NULL DEFAULT false,
  state        text NOT NULL DEFAULT 'queued'
               CHECK (state IN ('queued', 'building', 'ready', 'failed', 'unsupported')),
  language     text,
  test_command text,
  dep_hash     text,
  image        text,
  base_sha     text,
  size_bytes   bigint,
  built_at     timestamptz,
  checked_at   timestamptz,
  error        text,
  updated_at   timestamptz NOT NULL DEFAULT now()
);
