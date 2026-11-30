-- Opaque host-owned mapping key, copied only from the signed entitlement.
-- Never use a client-supplied session reference as projection authority.
ALTER TABLE sessions
  ADD COLUMN host_reference TEXT CHECK (
    host_reference IS NULL OR length(host_reference) BETWEEN 1 AND 256
  );
