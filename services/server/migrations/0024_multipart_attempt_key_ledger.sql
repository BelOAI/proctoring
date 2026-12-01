CREATE TABLE evidence_multipart_attempt_keys (
  session_id UUID NOT NULL,
  object_id UUID NOT NULL,
  object_key TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (session_id, object_id, object_key),
  FOREIGN KEY (session_id, object_id)
    REFERENCES evidence_objects(session_id, object_id) ON DELETE CASCADE
);

INSERT INTO evidence_multipart_attempt_keys(session_id, object_id, object_key)
SELECT session_id, object_id, object_key
FROM evidence_multipart_uploads
ON CONFLICT DO NOTHING;
