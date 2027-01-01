-- Juris Vault AI — court case sync Phases E/F: summary cache +
-- tribunal alias identifiers + linked-case relations.
--
-- Additive and idempotent. summary/headnote columns already exist
-- (011); Phase E adds the cache key (latest-order hash), model
-- label, method (llm|extractive — extractive is labelled, never
-- presented as AI), key facts and order/chunk citations. Phase F
-- columns (aliases, relations) are appended in the same file
-- before first deploy, keeping the court-sync set at 010–014.

ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS key_facts JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS summary_hash TEXT;
ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS summary_model TEXT;
ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS summary_method TEXT;
ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS summary_citations JSONB NOT NULL DEFAULT '[]'::jsonb;

-- Phase F: alias identifiers + linked-case relations on the case,
-- adapter config on the registry court row.
ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS aliases JSONB NOT NULL DEFAULT '{}'::jsonb;
ALTER TABLE court_cases ADD COLUMN IF NOT EXISTS relations JSONB NOT NULL DEFAULT '[]'::jsonb;
CREATE INDEX IF NOT EXISTS idx_court_cases_aliases ON court_cases USING GIN (aliases);

ALTER TABLE courts ADD COLUMN IF NOT EXISTS deep_link_template TEXT;
ALTER TABLE courts ADD COLUMN IF NOT EXISTS identifier_schemes JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE courts ADD COLUMN IF NOT EXISTS alias_of TEXT;
ALTER TABLE courts ADD COLUMN IF NOT EXISTS adapter_note TEXT;
