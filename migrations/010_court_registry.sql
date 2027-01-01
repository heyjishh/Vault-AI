-- Juris Vault AI — court registry (court case sync, Phase A).
--
-- Additive and idempotent. The registry is config: families
-- (Supreme Court / High Court / Tribunal) -> courts -> benches ->
-- case types. Rows are seeded idempotently at server boot from the
-- checked-in seed (scripts/seed_court_registry.py ->
-- crates/server/src/court_registry_seed.json, embedded in the
-- binary); the API serves the embedded copy, these tables exist so
-- later phases (court_cases, links) can join against stable codes.
-- Spec: docs/superpowers/specs/2027-01-01-court-case-sync-design.md
--
-- No foreign keys, following 001/002: referential integrity is the
-- app's job. bench_code '' means court-wide case type (tribunals);
-- HC case types are per-bench. live_status: live | partial |
-- not_live (seeded best-effort where a forum is still rolling out,
-- e.g. GSTAT state benches, DRT multi-instance cities).

CREATE TABLE IF NOT EXISTS court_families (
    code   TEXT PRIMARY KEY,
    name   TEXT NOT NULL,
    sort   BIGINT NOT NULL DEFAULT 0,
    active BOOLEAN NOT NULL DEFAULT true
);

CREATE TABLE IF NOT EXISTS courts (
    code             TEXT PRIMARY KEY,
    family_code      TEXT NOT NULL,
    name             TEXT NOT NULL,
    cnr_prefixes     TEXT[] NOT NULL DEFAULT '{}',
    portal_url       TEXT,
    deep_link        TEXT,
    identifier_modes TEXT[] NOT NULL DEFAULT '{}',
    search_modes     TEXT[] NOT NULL DEFAULT '{}',
    live_status      TEXT NOT NULL DEFAULT 'live'
                     CHECK (live_status IN ('live', 'partial', 'not_live')),
    sort             BIGINT NOT NULL DEFAULT 0,
    active           BOOLEAN NOT NULL DEFAULT true
);
CREATE INDEX IF NOT EXISTS idx_courts_family ON courts (family_code, sort);

CREATE TABLE IF NOT EXISTS court_benches (
    code         TEXT PRIMARY KEY,
    court_code   TEXT NOT NULL,
    name         TEXT NOT NULL,
    cnr_prefixes TEXT[] NOT NULL DEFAULT '{}',
    portal_url   TEXT,
    deep_link    TEXT,
    live_status  TEXT NOT NULL DEFAULT 'live'
                 CHECK (live_status IN ('live', 'partial', 'not_live')),
    sort         BIGINT NOT NULL DEFAULT 0,
    active       BOOLEAN NOT NULL DEFAULT true
);
CREATE INDEX IF NOT EXISTS idx_court_benches_court ON court_benches (court_code, sort);

CREATE TABLE IF NOT EXISTS court_case_types (
    court_code TEXT NOT NULL,
    bench_code TEXT NOT NULL DEFAULT '',
    code       TEXT NOT NULL,
    label      TEXT NOT NULL,
    sort       BIGINT NOT NULL DEFAULT 0,
    active     BOOLEAN NOT NULL DEFAULT true,
    PRIMARY KEY (court_code, bench_code, code)
);
CREATE INDEX IF NOT EXISTS idx_court_case_types_court
    ON court_case_types (court_code, bench_code, sort);
