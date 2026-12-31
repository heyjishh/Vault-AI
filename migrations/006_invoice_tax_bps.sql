-- Juris Vault AI — invoice tax rate + number uniqueness
-- (Phase 3 Task 13).
--
-- Additive and idempotent. client_invoices / client_payments
-- landed in 004 ahead of their API; tax is entered as integer
-- basis points (1800 = 18% GST) and tax_paise is derived in the
-- app in exact integer arithmetic (subtotal * tax_bps / 10000,
-- half-up) — never a float. Invoice numbers are unique per Space,
-- case-insensitive; the app enforces it and this index is the
-- backstop (the table has had no writer before Task 13, so no
-- existing duplicates can block index creation).
ALTER TABLE client_invoices ADD COLUMN IF NOT EXISTS tax_bps BIGINT
    NOT NULL DEFAULT 0 CHECK (tax_bps >= 0 AND tax_bps <= 10000);
CREATE UNIQUE INDEX IF NOT EXISTS idx_client_invoices_space_number
    ON client_invoices (space_id, lower(number));
CREATE INDEX IF NOT EXISTS idx_client_payments_space
    ON client_payments (space_id, paid_on);
