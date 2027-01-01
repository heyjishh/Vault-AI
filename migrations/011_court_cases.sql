-- Juris Vault AI — court_cases grouping (court case sync, Phase B).
--
-- Additive and idempotent. One row per real case, grouped from the
-- corpus documents that belong to it (canonical_key: CNR when known,
-- else COURT:BENCH:TYPE:NUMBER:YEAR). Documents/hearings hang off
-- the key; links tie a case to a matter (Space provenance, no admin
-- bypass in routes); snapshots/change events are the Phase C/D
-- sync-diff substrate. Party/judge/advocate lists are JSONB arrays
-- of display names, deduped app-side by normalised name.
-- No foreign keys, following 001/002/010. Dates are DATE (order /
-- hearing days), timestamps TIMESTAMPTZ.
-- RESERVED schema: the court-case store is court_cases.json;
-- nothing reads/writes these tables yet.
-- NULLS NOT DISTINCT (PostgreSQL 15+) so undated orders/hearings
-- dedupe instead of multiplying on every sync.

CREATE TABLE IF NOT EXISTS court_cases (
    canonical_key    TEXT PRIMARY KEY,
    court_code       TEXT NOT NULL,
    bench_code       TEXT,
    case_type        TEXT,
    case_number      TEXT,
    case_year        BIGINT,
    cnr              TEXT,
    title            TEXT,
    petitioners      JSONB NOT NULL DEFAULT '[]'::jsonb,
    respondents      JSONB NOT NULL DEFAULT '[]'::jsonb,
    judges           JSONB NOT NULL DEFAULT '[]'::jsonb,
    advocates        JSONB NOT NULL DEFAULT '[]'::jsonb,
    status           TEXT,
    disposal_nature  TEXT,
    filing_number    TEXT,
    filing_date      DATE,
    registration_number TEXT,
    registration_date DATE,
    first_hearing_date DATE,
    next_hearing_date  DATE,
    last_order_date  DATE,
    last_synced_at   TIMESTAMPTZ,
    source           TEXT NOT NULL DEFAULT 'corpus',
    provenance       JSONB NOT NULL DEFAULT '{}'::jsonb,
    summary          TEXT,
    summary_generated_at TIMESTAMPTZ,
    headnote         TEXT,
    headnote_generated_at TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_court_cases_court
    ON court_cases (court_code, bench_code, case_type, case_number, case_year);
CREATE UNIQUE INDEX IF NOT EXISTS idx_court_cases_cnr
    ON court_cases (cnr) WHERE cnr IS NOT NULL;

CREATE TABLE IF NOT EXISTS court_case_documents (
    case_key     TEXT NOT NULL,
    doc_id       TEXT,
    source_uri   TEXT NOT NULL,
    order_date   DATE,
    content_hash TEXT NOT NULL,
    title        TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (case_key, order_date, content_hash)
);
CREATE INDEX IF NOT EXISTS idx_court_case_documents_case
    ON court_case_documents (case_key, order_date);

CREATE TABLE IF NOT EXISTS court_case_hearings (
    case_key       TEXT NOT NULL,
    business_date  DATE,
    hearing_date   DATE,
    purpose        TEXT,
    judge          TEXT,
    cause_list_type TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (case_key, business_date, hearing_date, purpose)
);
CREATE INDEX IF NOT EXISTS idx_court_case_hearings_case
    ON court_case_hearings (case_key, hearing_date);

CREATE TABLE IF NOT EXISTS court_case_links (
    matter_id  TEXT NOT NULL,
    case_key   TEXT NOT NULL,
    space_id   TEXT,
    created_by TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (matter_id, case_key)
);
CREATE INDEX IF NOT EXISTS idx_court_case_links_case
    ON court_case_links (case_key);

CREATE TABLE IF NOT EXISTS court_case_snapshots (
    id         TEXT PRIMARY KEY,
    case_key   TEXT NOT NULL,
    source     TEXT NOT NULL,
    payload    JSONB NOT NULL DEFAULT '{}'::jsonb,
    fetched_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_court_case_snapshots_case
    ON court_case_snapshots (case_key, fetched_at);

CREATE TABLE IF NOT EXISTS court_change_events (
    id         TEXT PRIMARY KEY,
    case_key   TEXT NOT NULL,
    field      TEXT NOT NULL,
    old_value  TEXT,
    new_value  TEXT,
    source     TEXT NOT NULL,
    detected_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_court_change_events_case
    ON court_change_events (case_key, detected_at);
