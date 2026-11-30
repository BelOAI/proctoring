CREATE TABLE live_view_leases (
  lease_id UUID PRIMARY KEY,
  session_id UUID NOT NULL REFERENCES sessions(id),
  role TEXT NOT NULL CHECK (role IN ('viewer','publisher')),
  participant_identity TEXT NOT NULL,
  issued_at TIMESTAMPTZ NOT NULL,
  expires_at TIMESTAMPTZ NOT NULL,
  revoked_at TIMESTAMPTZ,
  removed_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK (expires_at > issued_at)
);

CREATE INDEX live_view_leases_active_session
  ON live_view_leases(session_id, role, expires_at)
  WHERE revoked_at IS NULL;
