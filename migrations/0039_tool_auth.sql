-- Tools that prove themselves to the system they read (docs/design/07-agent-tools.md, "Kinds of proof"):
-- what kind of proof the broker gives, its settings that are not secret, and the paths an agent may read.
-- The secrets themselves stay in files on the host, never in this table.
ALTER TABLE agent_tools
  ADD COLUMN auth_kind   text    NOT NULL DEFAULT 'header' CHECK (auth_kind IN ('header', 'basic', 'accurate')),
  ADD COLUMN auth_config jsonb   NOT NULL DEFAULT '{}',
  ADD COLUMN allow_paths text[]  NOT NULL DEFAULT '{}';
