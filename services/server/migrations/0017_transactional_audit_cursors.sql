ALTER TABLE audit_events ADD COLUMN cursor BIGINT;

WITH numbered AS (
  SELECT id, row_number() OVER (PARTITION BY session_id ORDER BY id) AS next_cursor
  FROM audit_events
)
UPDATE audit_events a SET cursor=n.next_cursor
FROM numbered n
WHERE n.id=a.id;

CREATE TABLE audit_session_cursors (
  session_id UUID PRIMARY KEY REFERENCES sessions(id),
  cursor BIGINT NOT NULL CHECK (cursor >= 0)
);
INSERT INTO audit_session_cursors(session_id,cursor)
SELECT session_id,max(cursor) FROM audit_events GROUP BY session_id;

ALTER TABLE audit_events ALTER COLUMN cursor SET NOT NULL;
CREATE UNIQUE INDEX audit_events_session_cursor_unique
  ON audit_events(session_id,cursor);

CREATE FUNCTION assign_session_audit_cursor() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  next_cursor BIGINT;
BEGIN
  INSERT INTO audit_session_cursors(session_id,cursor)
    VALUES(NEW.session_id,1)
    ON CONFLICT(session_id) DO UPDATE
      SET cursor=audit_session_cursors.cursor+1
    RETURNING cursor INTO next_cursor;
  NEW.cursor := next_cursor;
  RETURN NEW;
END;
$$;
CREATE TRIGGER audit_events_assign_session_cursor
  BEFORE INSERT ON audit_events FOR EACH ROW
  EXECUTE FUNCTION assign_session_audit_cursor();
