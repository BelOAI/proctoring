-- Validate under the weaker lock after the preceding DDL transaction commits.
ALTER TABLE evidence_objects VALIDATE CONSTRAINT evidence_objects_verification_state;
