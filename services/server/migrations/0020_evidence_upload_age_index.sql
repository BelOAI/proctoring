CREATE INDEX evidence_upload_pending_age
  ON evidence_objects (created_at)
  WHERE state = 'uploading';
