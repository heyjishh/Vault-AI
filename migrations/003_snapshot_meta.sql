-- Snapshot generation guard (additive, idempotent).
-- Each server boot claims a new epoch in the '__epoch__' row; whole-
-- table snapshot replaces record their boot generation per key and
-- are refused when a newer generation is already recorded, so a
-- stale second process cannot delete a newer process's rows.
CREATE TABLE IF NOT EXISTS snapshot_meta (
    key        TEXT PRIMARY KEY,
    generation BIGINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
