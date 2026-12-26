-- An upload-only grant is derived during admission. Older credentials remain
-- valid for the desktop but cannot be delegated retroactively.
ALTER TABLE sessions ADD COLUMN transfer_hash text CHECK (transfer_hash ~ '^[0-9a-f]{64}$');
