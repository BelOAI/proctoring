ALTER TABLE sessions
  ADD COLUMN retention_purge_lock_at TIMESTAMPTZ,
  ADD COLUMN retained_deleted_at TIMESTAMPTZ;

ALTER TABLE evidence_objects
  DROP CONSTRAINT evidence_objects_state_check,
  ADD CONSTRAINT evidence_objects_state_check
    CHECK (state IN ('uploading','verified','deleted')),
  ADD COLUMN retention_deleted_at TIMESTAMPTZ;

CREATE INDEX sessions_due_retention
  ON sessions(retention_deadline)
  WHERE retained_deleted_at IS NULL;
