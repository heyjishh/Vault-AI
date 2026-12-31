-- Juris Vault AI — clients and money schema (Phase 2 Task 9;
-- fee/invoice/payment tables land here ahead of Phase 3 Tasks
-- 12-13, whose APIs are the first writers).
--
-- Additive and idempotent: safe to apply to a database that already
-- has 001-003, and safe to re-apply. Conventions follow 002: TEXT
-- ids, TIMESTAMPTZ UTC timestamps, money as integer paise (BIGINT),
-- no foreign keys (whole-table snapshot replaces elsewhere would
-- break them; referential integrity is the app's job), space_id
-- denormalised onto every row for Space-role permission checks.
-- Clients are Space-scoped, never world-visible: viewer reads,
-- editor writes, owner deletes (enforced in routes).

-- One client, many matters. The link lives on the matter; deleting
-- a client is refused in the app while any matter links to it.
ALTER TABLE matters ADD COLUMN IF NOT EXISTS client_id TEXT;
CREATE INDEX IF NOT EXISTS idx_matters_client ON matters (client_id);

CREATE TABLE IF NOT EXISTS clients (
    id         TEXT PRIMARY KEY,
    space_id   TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL DEFAULT 'individual'
               CHECK (kind IN ('individual', 'company')),
    email      TEXT,
    phone      TEXT,
    address    TEXT,
    notes      TEXT,
    created_by TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_clients_space ON clients (space_id, name);

-- Phase 3 (Tasks 12-13). amount_paise is integer paise, never a
-- float; negative fee entries and non-positive payments are
-- rejected here and in the app. entry_date / issued_on / due_on /
-- paid_on are TIMESTAMPTZ like every other date column (stored
-- UTC, displayed Asia/Kolkata); the app writes the date's instant.
CREATE TABLE IF NOT EXISTS fee_entries (
    id           TEXT PRIMARY KEY,
    matter_id    TEXT NOT NULL,
    space_id     TEXT NOT NULL,
    kind         TEXT NOT NULL DEFAULT 'fee'
                 CHECK (kind IN ('fee', 'expense', 'time')),
    amount_paise BIGINT NOT NULL CHECK (amount_paise >= 0),
    description  TEXT NOT NULL DEFAULT '',
    entry_date   TIMESTAMPTZ NOT NULL,
    billable     BOOLEAN NOT NULL DEFAULT TRUE,
    invoice_id   TEXT,
    created_by   TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_fee_entries_matter ON fee_entries (matter_id, entry_date);
CREATE INDEX IF NOT EXISTS idx_fee_entries_invoice ON fee_entries (invoice_id);

CREATE TABLE IF NOT EXISTS client_invoices (
    id              TEXT PRIMARY KEY,
    space_id        TEXT NOT NULL,
    client_id       TEXT NOT NULL,
    matter_id       TEXT,
    number          TEXT NOT NULL,
    amount_paise    BIGINT NOT NULL CHECK (amount_paise >= 0),
    tax_paise       BIGINT NOT NULL DEFAULT 0 CHECK (tax_paise >= 0),
    status          TEXT NOT NULL DEFAULT 'draft'
                    CHECK (status IN ('draft', 'sent', 'paid', 'overdue', 'void')),
    issued_on       TIMESTAMPTZ,
    due_on          TIMESTAMPTZ,
    pdf_document_id TEXT,
    created_by      TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_client_invoices_client ON client_invoices (client_id);
CREATE INDEX IF NOT EXISTS idx_client_invoices_space_status
    ON client_invoices (space_id, status);

CREATE TABLE IF NOT EXISTS client_payments (
    id           TEXT PRIMARY KEY,
    space_id     TEXT NOT NULL,
    invoice_id   TEXT NOT NULL,
    amount_paise BIGINT NOT NULL CHECK (amount_paise > 0),
    paid_on      TIMESTAMPTZ NOT NULL,
    method       TEXT NOT NULL DEFAULT '',
    reference    TEXT,
    created_by   TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_client_payments_invoice ON client_payments (invoice_id);
