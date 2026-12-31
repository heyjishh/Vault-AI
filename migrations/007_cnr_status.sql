-- Juris Vault AI — CNR v1 (Phase 4 Task 16).
--
-- Additive and idempotent. cnr_court_level says which official
-- eCourts portal a CNR is checked on (district | high_court).
-- status_* stamps a manual status import (the user reads the
-- official portal themselves and types stage/next date back —
-- the server makes no external call); last_order_date is the
-- order date they copied. Case data, stripped like the rest.
ALTER TABLE matters ADD COLUMN IF NOT EXISTS cnr_court_level TEXT
    CHECK (cnr_court_level IS NULL OR cnr_court_level IN ('district', 'high_court'));
ALTER TABLE matters ADD COLUMN IF NOT EXISTS status_source TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS status_checked_at TIMESTAMPTZ;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS status_checked_by TEXT;
ALTER TABLE matters ADD COLUMN IF NOT EXISTS last_order_date TIMESTAMPTZ;
