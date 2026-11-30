-- The lease reaper and operational metrics only inspect leases that have not
-- yet been removed from LiveKit. Keep those bounded separately from retained
-- historical lease rows, and provide the reaper's expiry ordering.
CREATE INDEX live_view_leases_unremoved_expiry
  ON live_view_leases(expires_at, lease_id)
  INCLUDE (session_id, role, revoked_at, participant_identity)
  WHERE removed_at IS NULL;
