ALTER TABLE sessions ADD COLUMN device_policy jsonb NOT NULL DEFAULT '{}'
  CHECK (jsonb_typeof(device_policy) = 'object');
