ALTER TABLE evidence_multipart_uploads
  DROP CONSTRAINT evidence_multipart_uploads_state_check;

ALTER TABLE evidence_multipart_uploads
  ADD CONSTRAINT evidence_multipart_uploads_state_check
  CHECK (state IN ('active','checking','completing','completed','aborted'));
