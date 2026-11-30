ALTER TABLE outbox ADD COLUMN collection_id UUID;
UPDATE outbox o SET collection_id=s.collection_id FROM sessions s WHERE s.id=o.aggregate_id;
ALTER TABLE outbox ALTER COLUMN collection_id SET NOT NULL;
ALTER TABLE outbox DROP CONSTRAINT outbox_pkey;
ALTER TABLE outbox ALTER COLUMN cursor DROP DEFAULT;

WITH numbered AS (
  SELECT collection_id, cursor,
         row_number() OVER (PARTITION BY collection_id ORDER BY cursor) AS next_cursor
  FROM outbox
)
UPDATE outbox o SET cursor=n.next_cursor
FROM numbered n
WHERE n.collection_id=o.collection_id AND n.cursor=o.cursor;

CREATE TABLE collection_change_cursors (
  collection_id UUID PRIMARY KEY,
  cursor BIGINT NOT NULL CHECK (cursor >= 0)
);
INSERT INTO collection_change_cursors(collection_id,cursor)
SELECT collection_id,max(cursor) FROM outbox GROUP BY collection_id;

ALTER TABLE outbox ADD CONSTRAINT outbox_collection_cursor_unique UNIQUE(collection_id,cursor);

CREATE FUNCTION assign_collection_change_cursor() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  target_collection_id UUID;
  next_cursor BIGINT;
BEGIN
  SELECT collection_id INTO target_collection_id FROM sessions WHERE id=NEW.aggregate_id;
  IF target_collection_id IS NULL THEN
    RAISE EXCEPTION 'outbox aggregate has no collection';
  END IF;
  NEW.collection_id := target_collection_id;
  INSERT INTO collection_change_cursors(collection_id,cursor)
    VALUES(target_collection_id,1)
    ON CONFLICT(collection_id) DO UPDATE
      SET cursor=collection_change_cursors.cursor+1
    RETURNING cursor INTO next_cursor;
  NEW.cursor := next_cursor;
  RETURN NEW;
END;
$$;
CREATE TRIGGER outbox_assign_collection_cursor
  BEFORE INSERT ON outbox FOR EACH ROW
  EXECUTE FUNCTION assign_collection_change_cursor();
