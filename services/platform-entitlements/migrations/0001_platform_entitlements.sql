CREATE TABLE platform_proctoring_eligibility (
  entitlement_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  subject TEXT NOT NULL CHECK (octet_length(subject) BETWEEN 1 AND 256 AND btrim(subject) <> ''),
  tour_id UUID NOT NULL,
  collection_id UUID NOT NULL,
  host_reference TEXT NOT NULL CHECK (octet_length(host_reference) BETWEEN 1 AND 256 AND btrim(host_reference) <> ''),
  eligible BOOLEAN NOT NULL,
  consented_at TIMESTAMPTZ,
  consent_revoked_at TIMESTAMPTZ,
  recording_opens_at TIMESTAMPTZ NOT NULL,
  recording_deadline TIMESTAMPTZ NOT NULL,
  retention_deadline TIMESTAMPTZ,
  scopes TEXT[] NOT NULL,
  capture_policy_version INTEGER NOT NULL CHECK (capture_policy_version > 0),
  process_risk_policy JSONB,
  live_media_policy JSONB,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK (recording_deadline > recording_opens_at),
  UNIQUE (subject, tour_id)
);

CREATE INDEX platform_proctoring_eligibility_tour
  ON platform_proctoring_eligibility (tour_id, subject)
  WHERE eligible;
