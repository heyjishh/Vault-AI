-- Juris Vault AI — court case sync Phase C: corpus-ingest queue
-- for public order PDFs found by lookup/manual import.
--
-- Additive and idempotent. Snapshots/change events already exist
-- (011). The queue holds source_uri + meta only; the ingest
-- pipeline fetches bytes (25MB cap app-side), hashes and chunks.
-- Unique (source_uri, content_hash) makes re-sync a no-op.

CREATE TABLE IF NOT EXISTS court_ingest_queue (
    id           TEXT PRIMARY KEY,
    case_key     TEXT NOT NULL,
    source_uri   TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    order_date   DATE,
    meta         JSONB NOT NULL DEFAULT '{}'::jsonb,
    status       TEXT NOT NULL DEFAULT 'queued',
    queued_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (source_uri, content_hash)
);
CREATE INDEX IF NOT EXISTS idx_court_ingest_queue_status
    ON court_ingest_queue (status, queued_at);
