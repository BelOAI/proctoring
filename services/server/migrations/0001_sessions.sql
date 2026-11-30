CREATE TABLE sessions (
  id UUID PRIMARY KEY,
  subject TEXT NOT NULL,
  entitlement_id TEXT NOT NULL,
  collection_id UUID NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('admitted','recording','uploading','completed','revoked')),
  scopes TEXT[] NOT NULL,
  capture_policy_version INTEGER NOT NULL CHECK (capture_policy_version > 0),
  recording_deadline TIMESTAMPTZ NOT NULL,
  upload_deadline TIMESTAMPTZ NOT NULL,
  retention_deadline TIMESTAMPTZ NOT NULL,
  credential_hash TEXT NOT NULL,
  revision BIGINT NOT NULL DEFAULT 0,
  last_sequence BIGINT NOT NULL DEFAULT 0,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE session_events (
  session_id UUID NOT NULL REFERENCES sessions(id),
  sequence BIGINT NOT NULL,
  event_id UUID NOT NULL,
  event_type TEXT NOT NULL,
  occurred_at TIMESTAMPTZ NOT NULL,
  payload JSONB NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY(session_id, sequence),
  UNIQUE(event_id)
);
CREATE INDEX sessions_subject_created ON sessions(subject, created_at DESC);
CREATE TABLE outbox (
  cursor BIGSERIAL PRIMARY KEY,
  aggregate_id UUID NOT NULL REFERENCES sessions(id),
  revision BIGINT NOT NULL,
  event_type TEXT NOT NULL,
  payload JSONB NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE(aggregate_id, revision)
);
