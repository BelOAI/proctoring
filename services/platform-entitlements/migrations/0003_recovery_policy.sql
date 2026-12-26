ALTER TABLE platform_proctoring_eligibility ADD COLUMN recovery_policy jsonb NOT NULL DEFAULT '{}'
  CHECK (jsonb_typeof(recovery_policy) = 'object');
