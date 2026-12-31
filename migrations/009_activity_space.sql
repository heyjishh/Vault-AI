-- Juris Vault AI — Space-stamped audit (ponytail fix wave 2, A10).
--
-- Additive and idempotent. Client/membership/money audit events
-- carry their Space so members can read client changes (which
-- have no matter) without an admin bypass. The app also bounds
-- audit rows loaded into RAM (newest window); this index serves
-- the per-Space audit read.
ALTER TABLE activity ADD COLUMN IF NOT EXISTS space_id TEXT;
CREATE INDEX IF NOT EXISTS idx_activity_space ON activity (space_id, created_at DESC);
