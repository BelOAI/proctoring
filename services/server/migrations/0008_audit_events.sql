CREATE TABLE audit_events (
  id BIGSERIAL PRIMARY KEY,
  session_id UUID NOT NULL REFERENCES sessions(id),
  collection_id UUID NOT NULL,
  actor_subject TEXT NOT NULL,
  action TEXT NOT NULL,
  details JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX audit_events_collection_cursor ON audit_events(collection_id,id);
CREATE INDEX audit_events_session_cursor ON audit_events(session_id,id);

CREATE FUNCTION audit_outbox_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  subject_id TEXT;
BEGIN
  SELECT COALESCE(NEW.payload->>'actor', NEW.payload->>'subject', s.subject, 'system:toolkit')
    INTO subject_id
    FROM sessions s WHERE s.id=NEW.aggregate_id;
  INSERT INTO audit_events(session_id,collection_id,actor_subject,action,details,created_at)
    VALUES(NEW.aggregate_id,NEW.collection_id,subject_id,NEW.event_type,
           NEW.payload-'actor'-'subject',COALESCE(NEW.created_at,now()));
  RETURN NEW;
END;
$$;

CREATE TRIGGER outbox_capture_audit
  AFTER INSERT ON outbox FOR EACH ROW
  EXECUTE FUNCTION audit_outbox_change();
