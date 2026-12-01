ALTER TABLE review_annotations
  ADD COLUMN ended_at_ms BIGINT;

ALTER TABLE review_annotations
  ADD CONSTRAINT review_annotations_interval_order
  CHECK (ended_at_ms IS NULL OR ended_at_ms >= at_ms);

CREATE INDEX review_annotations_session_interval
  ON review_annotations(session_id, at_ms, ended_at_ms, sequence)
  WHERE ended_at_ms IS NOT NULL;
