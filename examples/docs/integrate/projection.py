"""One durable HTTP change-feed page per invocation; apply and cursor commit are atomic."""
import asyncio
import json
import os
import sqlite3
from proctoring_sdk import ProctoringClient


async def main() -> None:
    origin = os.environ["PROCTORING_API_ORIGIN"]
    token = os.environ["PROCTORING_PROJECTION_TOKEN"]
    collection_id = os.environ["PROCTORING_COLLECTION_ID"]
    db_path = os.environ.get("PROJECTION_DB", "projection.sqlite3")
    db = sqlite3.connect(db_path)
    db.execute("CREATE TABLE IF NOT EXISTS projection_cursor (collection_id TEXT PRIMARY KEY, cursor INTEGER NOT NULL)")
    db.execute("CREATE TABLE IF NOT EXISTS toolkit_events (collection_id TEXT NOT NULL, cursor INTEGER NOT NULL, session_id TEXT NOT NULL, event_type TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(collection_id, cursor))")
    row = db.execute("SELECT cursor FROM projection_cursor WHERE collection_id = ?", (collection_id,)).fetchone()
    after = row[0] if row else 0
    client = ProctoringClient(origin, token)
    try:
        page = await client.changes(collection_id, after=after)
    finally:
        await client.aclose()
    # Commit every event and next_cursor together. Duplicate page delivery is safe.
    with db:
        db.executemany(
            "INSERT OR IGNORE INTO toolkit_events(collection_id,cursor,session_id,event_type,payload) VALUES(?,?,?,?,?)",
            [(collection_id, event.cursor, event.session_id, event.event_type,
              json.dumps(event.payload, separators=(",", ":")))
             for event in page.items],
        )
        db.execute("INSERT INTO projection_cursor(collection_id,cursor) VALUES(?,?) ON CONFLICT(collection_id) DO UPDATE SET cursor=excluded.cursor",
                   (collection_id, page.next_cursor))
    print(f"applied {len(page.items)} events; committed cursor {page.next_cursor}")


if __name__ == "__main__":
    asyncio.run(main())
