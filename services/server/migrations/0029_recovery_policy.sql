ALTER TABLE sessions ADD COLUMN recovery_policy jsonb NOT NULL DEFAULT '{}'
  CHECK (jsonb_typeof(recovery_policy) = 'object');

-- The original capacity events stay immutable. One result per disjoint
-- interval, even after a lease transfer or lost HTTP acknowledgement.
CREATE TABLE analysis_recovery_windows (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    session_id uuid NOT NULL,
    object_id uuid NOT NULL,
    detector text NOT NULL CHECK (detector IN ('face_presence','screen_ocr')),
    start_ms bigint NOT NULL CHECK (start_ms > 0),
    end_ms bigint NOT NULL CHECK (end_ms > start_ms AND end_ms - start_ms <= 10000),
    result jsonb,
    FOREIGN KEY (session_id,object_id) REFERENCES evidence_objects(session_id,object_id) ON DELETE CASCADE,
    UNIQUE(session_id,object_id,start_ms)
);
CREATE INDEX analysis_recovery_pending ON analysis_recovery_windows(session_id,id) WHERE result IS NULL;
CREATE INDEX analysis_recovery_timeline ON analysis_recovery_windows(session_id,start_ms,id);
CREATE INDEX analysis_capacity_events ON session_events(session_id,occurred_at,sequence)
    WHERE event_type='analysis.capacity';
