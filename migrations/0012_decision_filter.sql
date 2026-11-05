-- A decision rejection is a completed processing outcome, NOT a wildlife
-- classification. No row is inserted in classifications for a rejection.
-- Keeping metadata on images preserves it across vision failures/completion.
-- NULL metadata on historical images means the filter was not run.
ALTER TABLE images ADD COLUMN decision_json TEXT;
ALTER TABLE images ADD COLUMN decision_rejected INTEGER NOT NULL DEFAULT 0
    CHECK (decision_rejected IN (0, 1));
CREATE INDEX idx_images_decision_rejected ON images(id)
    WHERE decision_rejected = 1;
