-- Juris Vault AI — invoice send snapshot + CNR-imported hearing
-- marker (ponytail fix wave 1, R7/A3 + R8/A8).
--
-- Additive and idempotent. snapshot_* freezes what a sent invoice
-- billed (client name, matter title, fee lines as JSON) so export
-- cannot change after rename/edit/void. hearings.source marks the
-- next hearing a manual eCourts (CNR) import created, so a
-- corrected re-import moves it instead of duplicating it.
ALTER TABLE client_invoices ADD COLUMN IF NOT EXISTS snapshot_client_name TEXT;
ALTER TABLE client_invoices ADD COLUMN IF NOT EXISTS snapshot_matter_title TEXT;
ALTER TABLE client_invoices ADD COLUMN IF NOT EXISTS snapshot_lines JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE hearings ADD COLUMN IF NOT EXISTS source TEXT;
