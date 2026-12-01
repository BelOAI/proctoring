ALTER TABLE live_view_leases
  ADD COLUMN removal_attempts INTEGER NOT NULL DEFAULT 0 CHECK (removal_attempts >= 0),
  ADD COLUMN removal_retry_at TIMESTAMPTZ,
  ADD COLUMN removal_claimed_until TIMESTAMPTZ;

CREATE INDEX live_view_leases_removal_retry
  ON live_view_leases(removal_retry_at NULLS FIRST, expires_at, lease_id)
  INCLUDE (session_id, role, participant_identity, revoked_at, removal_claimed_until)
  WHERE removed_at IS NULL;
