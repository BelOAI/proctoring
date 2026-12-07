CREATE TABLE upload_relay_rate_limits (
  direction TEXT PRIMARY KEY CHECK (direction IN ('ingress', 'egress')),
  next_available_at TIMESTAMPTZ NOT NULL DEFAULT '-infinity'
);

INSERT INTO upload_relay_rate_limits(direction)
VALUES ('ingress'), ('egress');
