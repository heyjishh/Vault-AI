-- Juris Vault AI — case management schema (Phase 1).
--
-- Additive only: nullable case columns on matters plus child tables
-- for parties, hearings, tasks. (Phase 2/3 clients/fees/invoices/
-- payments tables were dropped from this migration before first
-- deploy — dead schema; they land with their own migration when
-- built. The client link column went with them: no registry.)
-- Existing workspaces load unchanged; case fields stay NULL until
-- filled. Spec: docs/superpowers/specs/2026-12-31-case-management-design.md
--
-- Conventions follow 001_system_db.sql: TEXT ids, TIMESTAMPTZ UTC
-- timestamps, money as integer paise (BIGINT). No foreign keys:
-- MatterStore persists by whole-table DELETE + re-INSERT, so an FK
-- from a child table to matters would fail or cascade-delete case
-- records on every matter save. Referential integrity is the app's
-- job, as with activity.matter_id and matters.space_id in 001.
-- space_id is denormalised onto every child row for permission
-- checks (Space roles govern all case data).

-- Case fields on the Workspace. next_hearing_at is deliberately not
-- here yet: it is derived from hearings and must land together with
-- the Matter field + upsert, or whole-table replace would wipe it.
ALTER TABLE matters ADD COLUMN IF NOT EXISTS case_number TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS cnr TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS court TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS bench TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS case_type TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS stage TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS filing_date TIMESTAMPTZ;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS responsible_user_id TEXT;
CREATE INDEX IF NOT EXISTS idx_matters_cnr ON matters (cnr);

CREATE TABLE IF NOT EXISTS case_parties (
    id         TEXT PRIMARY KEY,
    matter_id  TEXT NOT NULL,
    space_id   TEXT NOT NULL,
    name       TEXT NOT NULL,
    role       TEXT NOT NULL DEFAULT 'other'
               CHECK (role IN ('petitioner', 'respondent', 'accused',
                               'complainant', 'other')),
    advocate   TEXT,
    contact    TEXT,
    created_by TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_case_parties_matter ON case_parties (matter_id);

-- hearing_at / next_date are UTC instants, displayed Asia/Kolkata
-- with weekday. A date is entered or confirmed by a human; AI may
-- only propose. order_document_id is a Vault (user-uploaded) doc.
CREATE TABLE IF NOT EXISTS hearings (
    id                TEXT PRIMARY KEY,
    matter_id         TEXT NOT NULL,
    space_id          TEXT NOT NULL,
    hearing_at        TIMESTAMPTZ NOT NULL,
    court             TEXT,
    bench             TEXT,
    purpose           TEXT NOT NULL DEFAULT '',
    outcome           TEXT,
    next_date         TIMESTAMPTZ,
    -- The hearing record next_date created (server-maintained link):
    -- correcting next_date moves that record, clearing removes it.
    next_hearing_id   TEXT,
    order_document_id TEXT,
    created_by        TEXT NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL,
    updated_at        TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_hearings_matter ON hearings (matter_id, hearing_at);
-- For a database where an earlier draft of 002 already ran.
ALTER TABLE hearings ADD COLUMN IF NOT EXISTS next_hearing_id TEXT;
CREATE INDEX IF NOT EXISTS idx_hearings_space ON hearings (space_id, hearing_at);

-- Limitation tasks cannot be silently deleted and complete only
-- with a note (enforced in the app; completion_note holds it).
CREATE TABLE IF NOT EXISTS case_tasks (
    id               TEXT PRIMARY KEY,
    matter_id        TEXT NOT NULL,
    space_id         TEXT NOT NULL,
    title            TEXT NOT NULL,
    due_at           TIMESTAMPTZ,
    assignee_user_id TEXT,
    status           TEXT NOT NULL DEFAULT 'open'
                     CHECK (status IN ('open', 'done')),
    priority         TEXT NOT NULL DEFAULT 'normal',
    kind             TEXT NOT NULL DEFAULT 'task'
                     CHECK (kind IN ('task', 'deadline', 'limitation')),
    completed_at     TIMESTAMPTZ,
    completion_note  TEXT,
    created_by       TEXT NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL,
    updated_at       TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_case_tasks_matter ON case_tasks (matter_id, due_at);
CREATE INDEX IF NOT EXISTS idx_case_tasks_space ON case_tasks (space_id, due_at);
