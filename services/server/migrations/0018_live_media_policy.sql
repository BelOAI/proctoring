ALTER TABLE sessions
  ADD COLUMN live_media_policy JSONB NOT NULL
    DEFAULT '{"version":1,"allowed_sources":["screen_share"]}'::jsonb;

CREATE TABLE live_media_consents (
  session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  source TEXT NOT NULL CHECK (source IN ('screen_share','microphone','camera','system_audio')),
  policy_version INTEGER NOT NULL CHECK (policy_version > 0),
  accepted_at TIMESTAMPTZ NOT NULL,
  revoked_at TIMESTAMPTZ,
  PRIMARY KEY(session_id, source, policy_version)
);

CREATE INDEX live_media_consents_active
  ON live_media_consents(session_id, policy_version, source)
  WHERE revoked_at IS NULL;
