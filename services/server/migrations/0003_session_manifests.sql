ALTER TABLE sessions
  ADD COLUMN capture_status TEXT NOT NULL DEFAULT 'pending' CHECK (capture_status IN ('pending','recording','complete','failed')),
  ADD COLUMN storage_status TEXT NOT NULL DEFAULT 'pending' CHECK (storage_status IN ('pending','complete')),
  ADD COLUMN media_validation_status TEXT NOT NULL DEFAULT 'pending' CHECK (media_validation_status IN ('pending','complete','failed')),
  ADD COLUMN review_status TEXT NOT NULL DEFAULT 'pending' CHECK (review_status IN ('pending','in_review','complete'));

ALTER TABLE evidence_objects
  ADD COLUMN media_validation_status TEXT NOT NULL DEFAULT 'pending' CHECK (media_validation_status IN ('pending','valid','invalid','unavailable')),
  ADD COLUMN review_status TEXT NOT NULL DEFAULT 'pending' CHECK (review_status IN ('pending','in_review','complete'));

CREATE TABLE session_manifests (
  session_id UUID PRIMARY KEY REFERENCES sessions(id),
  manifest_id UUID NOT NULL UNIQUE,
  object_ids UUID[] NOT NULL,
  coverage JSONB NOT NULL,
  final_event_sequence BIGINT NOT NULL CHECK (final_event_sequence >= 0),
  sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
  completed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
