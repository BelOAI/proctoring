CREATE TABLE evidence_objects (
  session_id UUID NOT NULL REFERENCES sessions(id),
  object_id UUID NOT NULL,
  source_id TEXT NOT NULL CHECK (length(source_id) BETWEEN 1 AND 128),
  segment_index BIGINT NOT NULL CHECK (segment_index >= 0),
  started_at_ms BIGINT NOT NULL CHECK (started_at_ms > 0),
  ended_at_ms BIGINT NOT NULL CHECK (ended_at_ms > started_at_ms),
  size_bytes BIGINT NOT NULL CHECK (size_bytes BETWEEN 1 AND 5368709120),
  content_type TEXT NOT NULL,
  sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
  content_md5 TEXT NOT NULL,
  object_key TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL CHECK (state IN ('uploading','verified')) DEFAULT 'uploading',
  storage_etag TEXT,
  stored_size_bytes BIGINT,
  verified_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (session_id, object_id),
  UNIQUE (session_id, source_id, segment_index),
  CHECK ((state = 'uploading' AND verified_at IS NULL) OR (state = 'verified' AND verified_at IS NOT NULL))
);
CREATE INDEX evidence_objects_session_state ON evidence_objects(session_id, state, started_at_ms);
