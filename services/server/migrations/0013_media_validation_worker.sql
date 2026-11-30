ALTER TABLE evidence_objects
  ADD COLUMN media_validation_lease_until TIMESTAMPTZ,
  ADD COLUMN media_validation_attempts INTEGER NOT NULL DEFAULT 0 CHECK (media_validation_attempts >= 0),
  ADD COLUMN media_validation_error TEXT CHECK (media_validation_error IS NULL OR octet_length(media_validation_error) <= 2048);

CREATE INDEX evidence_media_validation_queue
  ON evidence_objects (verified_at, session_id, object_id)
  WHERE state = 'verified' AND media_validation_status = 'pending';
