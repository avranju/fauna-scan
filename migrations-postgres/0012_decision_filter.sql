-- Match SQLite: rejected decisions are completed processing, not negative
-- wildlife classifications. Metadata survives subsequent vision processing.
ALTER TABLE images ADD COLUMN decision_json TEXT;
ALTER TABLE images ADD COLUMN decision_rejected BIGINT NOT NULL DEFAULT 0
    CHECK (decision_rejected IN (0, 1));
CREATE INDEX idx_images_decision_rejected ON images(id)
    WHERE decision_rejected = 1;
