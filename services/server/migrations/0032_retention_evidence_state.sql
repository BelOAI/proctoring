-- 0007 extended the single-column state constraint, but the second
-- table-level CHECK in 0002 still rejected every retention tombstone.
-- Both verified and unfinished uploads are subject to retention. Preserve
-- the original verification timestamp, if any, for an auditable receipt.
ALTER TABLE evidence_objects
    DROP CONSTRAINT evidence_objects_check1,
    ADD CONSTRAINT evidence_objects_verification_state CHECK (
        (state = 'uploading' AND verified_at IS NULL AND retention_deleted_at IS NULL)
        OR (state = 'verified' AND verified_at IS NOT NULL AND retention_deleted_at IS NULL)
        OR (state = 'deleted' AND retention_deleted_at IS NOT NULL)
    ) NOT VALID;
