-- Juris Vault AI — fee time-entry columns (Phase 3 Task 12).
--
-- Additive and idempotent. fee_entries landed in 004 ahead of its
-- API; time entries additionally record minutes worked and the
-- hourly rate in paise, from which the app derives amount_paise
-- in exact integer arithmetic (minutes * rate / 60, half-up).
-- NULL for fee/expense entries. Fee-access grants need no schema:
-- they ride the Space members JSON (fee_access flag per member).
ALTER TABLE fee_entries ADD COLUMN IF NOT EXISTS minutes BIGINT
    CHECK (minutes IS NULL OR minutes > 0);
ALTER TABLE fee_entries ADD COLUMN IF NOT EXISTS rate_paise_per_hour BIGINT
    CHECK (rate_paise_per_hour IS NULL OR rate_paise_per_hour > 0);
