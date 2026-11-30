-- Juris Vault AI — system database schema (RDS PostgreSQL).
--
-- Replaces the JSON snapshot files under LEGAL_RAG_DATA_DIR for all
-- system state. SereneDB stays the vector store; chunks.json,
-- private_vault.json and originals/ are untouched by this schema.
--
-- Conventions:
--   * ids are TEXT (UUID strings, as in the JSON snapshots).
--   * timestamps are TIMESTAMPTZ (the app always writes UTC).
--   * free-form / nested payloads are JSONB, matching the JSON shapes.
--   * the migration binary (migrate-json-to-pg) upserts into these
--     tables, so re-running it is safe.
--   * apply with: psql "$DATABASE_URL" -f migrations/001_system_db.sql
--     (the migrate-json-to-pg binary applies it first, then migrates).

CREATE TABLE IF NOT EXISTS users (
    id            TEXT PRIMARY KEY,
    email         TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL,
    role          TEXT NOT NULL DEFAULT 'user'
);

CREATE TABLE IF NOT EXISTS agent_chats (
    id          TEXT PRIMARY KEY,
    owner_email TEXT NOT NULL,
    matter_id   TEXT,
    matter_ids  JSONB NOT NULL DEFAULT '[]'::jsonb,
    title       TEXT NOT NULL,
    events      JSONB NOT NULL DEFAULT '[]'::jsonb,
    profile     TEXT NOT NULL DEFAULT 'full',
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_chats_owner ON agent_chats (owner_email, updated_at DESC);

CREATE TABLE IF NOT EXISTS chat_messages (
    thread_id   TEXT NOT NULL REFERENCES agent_chats (id) ON DELETE CASCADE,
    idx         BIGINT NOT NULL,
    role        TEXT NOT NULL,
    text        TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL,
    run_id      TEXT,
    tokens      BIGINT NOT NULL DEFAULT 0,
    stopped     TEXT,
    trace       JSONB NOT NULL DEFAULT '[]'::jsonb,
    citations   JSONB NOT NULL DEFAULT '[]'::jsonb,
    edit_ids    JSONB NOT NULL DEFAULT '[]'::jsonb,
    export_ids  JSONB NOT NULL DEFAULT '[]'::jsonb,
    doc_ids     JSONB NOT NULL DEFAULT '[]'::jsonb,
    thinking    JSONB NOT NULL DEFAULT '[]'::jsonb,
    PRIMARY KEY (thread_id, idx)
);

CREATE TABLE IF NOT EXISTS agent_runs (
    id          TEXT PRIMARY KEY,
    owner_email TEXT NOT NULL,
    kind        TEXT NOT NULL,
    name        TEXT NOT NULL,
    input       TEXT NOT NULL,
    status      TEXT NOT NULL,
    steps       BIGINT NOT NULL DEFAULT 0,
    tokens      BIGINT NOT NULL DEFAULT 0,
    report      TEXT NOT NULL,
    error       TEXT,
    trace       JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_at  TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_runs_owner ON agent_runs (owner_email, created_at DESC);

CREATE TABLE IF NOT EXISTS activity (
    id             TEXT PRIMARY KEY,
    user_id        TEXT NOT NULL,
    user_email     TEXT NOT NULL,
    kind           TEXT NOT NULL,
    title          TEXT NOT NULL,
    detail         TEXT NOT NULL DEFAULT '',
    matter_id      TEXT,
    result_excerpt TEXT NOT NULL DEFAULT '',
    payload        JSONB,
    citations      BIGINT NOT NULL DEFAULT 0,
    tokens         BIGINT NOT NULL DEFAULT 0,
    created_at     TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_activity_user ON activity (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_activity_matter ON activity (matter_id, created_at DESC);

CREATE TABLE IF NOT EXISTS matters (
    id           TEXT PRIMARY KEY,
    title        TEXT NOT NULL,
    client       TEXT NOT NULL DEFAULT '',
    kind         TEXT NOT NULL DEFAULT '',
    status       TEXT NOT NULL DEFAULT 'Active',
    notes        TEXT NOT NULL DEFAULT '',
    document_ids JSONB NOT NULL DEFAULT '[]'::jsonb,
    is_default   BOOLEAN NOT NULL DEFAULT FALSE,
    space_id     TEXT,
    created_by   TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS documents (
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    source_uri  TEXT NOT NULL,
    chars       BIGINT NOT NULL DEFAULT 0,
    chunks      BIGINT NOT NULL DEFAULT 0,
    chunk_ids   JSONB NOT NULL DEFAULT '[]'::jsonb,
    ingested_at TIMESTAMPTZ NOT NULL,
    meta        JSONB NOT NULL DEFAULT '{}'::jsonb,
    uploaded_by TEXT
);

CREATE TABLE IF NOT EXISTS document_status (
    -- No FOREIGN KEY to documents(id): status rows legitimately
    -- outlive the registry — a failed or interrupted upload never
    -- enters the registry, yet its status row is the record of the
    -- failure (Piece 75 sweep). An FK would reject those rows and
    -- fail the whole 5-minute snapshot batch.
    doc_id      TEXT PRIMARY KEY,
    file_name   TEXT NOT NULL,
    status      TEXT NOT NULL,
    error       TEXT,
    chunks      BIGINT NOT NULL DEFAULT 0,
    modal_items BIGINT NOT NULL DEFAULT 0,
    updated_at  TIMESTAMPTZ NOT NULL
);

-- Key/value JSONB: one row, key = 'settings', holds the whole
-- Settings object (default_mode, prompts, brand, tabs, ...).
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS prompts (
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    category    TEXT NOT NULL,
    owner_email TEXT,
    shared      BOOLEAN NOT NULL DEFAULT FALSE,
    suggested   BOOLEAN NOT NULL DEFAULT FALSE,
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_prompts_owner ON prompts (owner_email);

CREATE TABLE IF NOT EXISTS prompt_stars (
    user_email TEXT NOT NULL,
    prompt_id  TEXT NOT NULL,
    PRIMARY KEY (user_email, prompt_id)
);

CREATE TABLE IF NOT EXISTS spaces (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    owner_id   TEXT NOT NULL,
    members    JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS annotations (
    id            TEXT PRIMARY KEY,
    question      TEXT NOT NULL,
    answer        TEXT NOT NULL,
    citations     JSONB NOT NULL DEFAULT '[]'::jsonb,
    qvec          JSONB NOT NULL DEFAULT '[]'::jsonb,
    scope_doc_ids JSONB,
    corpus_fp     TEXT NOT NULL,
    source        TEXT NOT NULL,
    created_by    TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL,
    enabled       BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE IF NOT EXISTS billing_subscriptions (
    user_id      TEXT PRIMARY KEY,
    plan_id      TEXT NOT NULL,
    status       TEXT NOT NULL,
    period_start TIMESTAMPTZ NOT NULL,
    period_end   TIMESTAMPTZ NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS billing_usage (
    user_id               TEXT PRIMARY KEY,
    period_start          TIMESTAMPTZ NOT NULL,
    llm_prompt_tokens     BIGINT NOT NULL DEFAULT 0,
    llm_completion_tokens BIGINT NOT NULL DEFAULT 0,
    embedding_tokens      BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS billing_payments (
    id                  TEXT PRIMARY KEY,
    order_id            TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    user_email          TEXT NOT NULL,
    plan_id             TEXT NOT NULL,
    amount_inr          BIGINT NOT NULL DEFAULT 0,
    provider            TEXT NOT NULL,
    provider_payment_id TEXT,
    checkout_url        TEXT,
    status              TEXT NOT NULL,
    utr                 TEXT,
    created_at          TIMESTAMPTZ NOT NULL,
    completed_at        TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS idx_billing_payments_user ON billing_payments (user_id, created_at DESC);

-- Key/value JSONB: one row, key = 'settings', holds PaymentSettings
-- (provider, YouPI base URL / merchant id / webhook secret).
CREATE TABLE IF NOT EXISTS billing_settings (
    key   TEXT PRIMARY KEY,
    value JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS document_edits (
    id           TEXT PRIMARY KEY,
    owner_email  TEXT NOT NULL,
    owner_id     TEXT NOT NULL,
    source       TEXT NOT NULL,
    kind         TEXT NOT NULL DEFAULT 'edit',
    matter_id    TEXT,
    chunk_count  BIGINT NOT NULL DEFAULT 0,
    format       TEXT,
    doc_id       TEXT NOT NULL,
    root_doc_id  TEXT NOT NULL,
    doc_title    TEXT NOT NULL,
    instruction  TEXT NOT NULL,
    status       TEXT NOT NULL,
    edited_text  TEXT NOT NULL DEFAULT '',
    text_hash    TEXT NOT NULL DEFAULT '',
    diff         JSONB NOT NULL DEFAULT '{}'::jsonb,
    run_id       TEXT,
    created_at   TIMESTAMPTZ NOT NULL,
    decided_at   TIMESTAMPTZ,
    approver     TEXT,
    result_doc_id TEXT,
    version      BIGINT,
    receipt      TEXT
);
CREATE INDEX IF NOT EXISTS idx_document_edits_owner ON document_edits (owner_email, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_document_edits_root ON document_edits (root_doc_id);

CREATE TABLE IF NOT EXISTS graph_entities (
    name        TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    description TEXT NOT NULL,
    chunk_ids   JSONB NOT NULL DEFAULT '[]'::jsonb
);

-- Relations have no natural id: the surrogate id is the hex sha256 of
-- "from|to|description", so identical relations dedupe and distinct
-- ones (same pair, different description) coexist.
CREATE TABLE IF NOT EXISTS graph_relations (
    id          TEXT PRIMARY KEY,
    from_name   TEXT NOT NULL,
    to_name     TEXT NOT NULL,
    description TEXT NOT NULL,
    chunk_ids   JSONB NOT NULL DEFAULT '[]'::jsonb
);
CREATE INDEX IF NOT EXISTS idx_graph_relations_from ON graph_relations (from_name);
CREATE INDEX IF NOT EXISTS idx_graph_relations_to ON graph_relations (to_name);

CREATE TABLE IF NOT EXISTS citator_edges (
    target          TEXT NOT NULL,
    kind            TEXT NOT NULL,
    source_doc_id   TEXT NOT NULL,
    source_chunk_id TEXT NOT NULL,
    source_title    TEXT,
    passage         TEXT NOT NULL,
    PRIMARY KEY (target, kind, source_doc_id, source_chunk_id)
);
CREATE INDEX IF NOT EXISTS idx_citator_edges_doc ON citator_edges (source_doc_id);

CREATE TABLE IF NOT EXISTS citator_v2_edges (
    target_name     TEXT NOT NULL,
    target_doc_id   TEXT,
    kind            TEXT NOT NULL,
    source_doc_id   TEXT NOT NULL,
    source_chunk_id TEXT NOT NULL,
    source_title    TEXT,
    passage         TEXT NOT NULL,
    linkage         TEXT,
    PRIMARY KEY (target_name, kind, source_doc_id, source_chunk_id)
);
CREATE INDEX IF NOT EXISTS idx_citator_v2_edges_doc ON citator_v2_edges (source_doc_id);

CREATE TABLE IF NOT EXISTS golden_rules (
    id               TEXT PRIMARY KEY,
    question         TEXT NOT NULL,
    expected_terms   JSONB NOT NULL DEFAULT '[]'::jsonb,
    expected_sources JSONB NOT NULL DEFAULT '[]'::jsonb,
    notes            TEXT NOT NULL DEFAULT '',
    source           TEXT NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL,
    last_result      JSONB
);

-- Key/value JSONB: one row, key = 'last_run', holds the RunSummary.
CREATE TABLE IF NOT EXISTS golden_meta (
    key   TEXT PRIMARY KEY,
    value JSONB NOT NULL
);

-- Chunk manifest: the done-docs resume record for full-corpus
-- chunking. One row per (document, chunk). The ingest path writes
-- pending -> processing -> done/failed as it chunks, but the writes
-- are BEST-EFFORT and never gate chunking: a missing table or a
-- failed write must not fail a chunk. A doc counts as done when
-- every one of its rows is 'done' (see db::manifest_done_doc_ids);
-- a doc with no rows (e.g. textless/modal-only) is not done here.
CREATE TABLE IF NOT EXISTS chunk_manifest (
    doc_id      TEXT NOT NULL,
    chunk_index BIGINT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('pending', 'processing', 'done', 'failed')),
    started_at  TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    error       TEXT,
    model       TEXT,
    PRIMARY KEY (doc_id, chunk_index)
);
CREATE INDEX IF NOT EXISTS idx_chunk_manifest_doc ON chunk_manifest (doc_id, status);
