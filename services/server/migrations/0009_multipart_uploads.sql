CREATE TABLE evidence_multipart_uploads (
  session_id UUID NOT NULL,
  object_id UUID NOT NULL,
  upload_id TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL CHECK (state IN ('active','completed','aborted')),
  part_size_bytes BIGINT NOT NULL CHECK (part_size_bytes >= 5242880),
  completed_etag TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY(session_id, object_id),
  FOREIGN KEY(session_id, object_id) REFERENCES evidence_objects(session_id, object_id)
);

CREATE TABLE evidence_multipart_parts (
  session_id UUID NOT NULL,
  object_id UUID NOT NULL,
  part_number INTEGER NOT NULL CHECK (part_number BETWEEN 1 AND 10000),
  size_bytes BIGINT NOT NULL CHECK (size_bytes > 0),
  content_md5 TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY(session_id, object_id, part_number),
  FOREIGN KEY(session_id, object_id)
    REFERENCES evidence_multipart_uploads(session_id, object_id) ON DELETE CASCADE
);
