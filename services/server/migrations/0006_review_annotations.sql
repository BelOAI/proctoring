ALTER TABLE sessions
  ADD COLUMN review_revision BIGINT NOT NULL DEFAULT 0 CHECK (review_revision >= 0);

CREATE TABLE review_annotations (
  session_id UUID NOT NULL REFERENCES sessions(id),
  annotation_id UUID NOT NULL,
  sequence BIGINT NOT NULL CHECK (sequence > 0),
  actor_subject TEXT NOT NULL,
  at_ms BIGINT NOT NULL CHECK (at_ms >= 0),
  text TEXT NOT NULL CHECK (length(text) BETWEEN 1 AND 2000),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY(session_id, annotation_id),
  UNIQUE(session_id, sequence)
);
CREATE INDEX review_annotations_session_time ON review_annotations(session_id, at_ms, sequence);
