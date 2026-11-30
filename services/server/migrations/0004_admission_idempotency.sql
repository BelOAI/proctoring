ALTER TABLE sessions ADD COLUMN admission_idempotency_key UUID;
CREATE UNIQUE INDEX sessions_subject_admission_key
  ON sessions(subject, admission_idempotency_key);
