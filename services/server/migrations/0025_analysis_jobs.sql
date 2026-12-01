CREATE TABLE analysis_jobs (
  id UUID PRIMARY KEY,
  session_id UUID NOT NULL REFERENCES sessions(id),
  collection_id UUID NOT NULL,
  profile_version INTEGER NOT NULL CHECK (profile_version > 0),
  state TEXT NOT NULL DEFAULT 'queued'
    CHECK (state IN ('queued','leased','retry','complete','dead_letter')),
  attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
  worker_id UUID,
  lease_expires_at TIMESTAMPTZ,
  next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  last_error_code TEXT CHECK (last_error_code IS NULL OR length(last_error_code) <= 96),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (session_id, profile_version),
  CHECK ((state = 'leased' AND worker_id IS NOT NULL AND lease_expires_at IS NOT NULL)
      OR (state <> 'leased' AND worker_id IS NULL AND lease_expires_at IS NULL))
);
CREATE INDEX analysis_jobs_ready ON analysis_jobs(next_attempt_at, created_at)
  WHERE state IN ('queued','retry');
CREATE INDEX analysis_jobs_expired_lease ON analysis_jobs(lease_expires_at)
  WHERE state = 'leased';

CREATE TABLE analysis_task_credentials (
  token_hash TEXT PRIMARY KEY,
  job_id UUID NOT NULL REFERENCES analysis_jobs(id) ON DELETE CASCADE,
  worker_id UUID NOT NULL,
  expires_at TIMESTAMPTZ NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX analysis_task_credentials_job ON analysis_task_credentials(job_id, expires_at);
