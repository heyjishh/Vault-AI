-- Juris Vault AI — court case sync Phase D: hearing proposals
-- from synced next-date changes.
--
-- Additive and idempotent. A proposal writes nothing to the
-- matter until a Space editor confirms (creates the hearing);
-- discard writes nothing. Change events (011) double as the
-- in-app alert source, derived on read per Space membership.

CREATE TABLE IF NOT EXISTS court_hearing_proposals (
    id            TEXT PRIMARY KEY,
    matter_id     TEXT NOT NULL,
    space_id      TEXT,
    case_key      TEXT NOT NULL,
    proposed_date DATE NOT NULL,
    source        TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'pending',
    hearing_id    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_court_hearing_proposals_case
    ON court_hearing_proposals (case_key, status);
CREATE INDEX IF NOT EXISTS idx_court_hearing_proposals_matter
    ON court_hearing_proposals (matter_id, status);
