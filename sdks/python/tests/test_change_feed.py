import json
import unittest
from collections.abc import AsyncIterator
from typing import Any

from proctoring_sdk.client import ProctoringClient, ProctoringError


COLLECTION = "collection-1"


def change_page(*cursors: int, collection_id: str = COLLECTION, next_cursor: int | None = None) -> dict[str, Any]:
    return {
        "collection_id": collection_id,
        "items": [
            {
                "cursor": cursor,
                "session_id": f"session-{cursor}",
                "revision": 1,
                "event_type": "session.admitted",
                "payload": {"revision": 1},
            }
            for cursor in cursors
        ],
        "next_cursor": next_cursor if next_cursor is not None else (cursors[-1] if cursors else 0),
    }


class FakeResponse:
    def __init__(self, payload: Any):
        self.payload = payload
        self.is_success = True
        self.content = b"{}"

    def json(self) -> Any:
        return self.payload


class FakeHttp:
    def __init__(self, payload: Any):
        self.payload = payload
        self.request_args: tuple[Any, ...] | None = None

    async def request(self, *args: Any, **kwargs: Any) -> FakeResponse:
        self.request_args = (args, kwargs)
        return FakeResponse(self.payload)

    async def aclose(self) -> None:
        pass


class FakeWebSocket:
    def __init__(self, messages: list[str | bytes]):
        self.messages = messages
        self.index = 0

    async def __aenter__(self) -> "FakeWebSocket":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        pass

    def __aiter__(self) -> AsyncIterator[str | bytes]:
        return self

    async def __anext__(self) -> str | bytes:
        if self.index >= len(self.messages):
            raise StopAsyncIteration
        message = self.messages[self.index]
        self.index += 1
        return message


class ChangeFeedClientTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        self.client = ProctoringClient("https://proctoring.example", "host-token")
        self.client.http = FakeHttp(change_page(6, 9))  # type: ignore[assignment]

    async def asyncTearDown(self) -> None:
        await self.client.aclose()

    async def test_changes_returns_valid_page_after_cursor(self) -> None:
        page = await self.client.changes(COLLECTION, after=5, limit=10)

        self.assertEqual(page.collection_id, COLLECTION)
        self.assertEqual([item.cursor for item in page.items], [6, 9])
        self.assertEqual(page.next_cursor, 9)

    async def test_changes_rejects_collection_mismatch_and_invalid_shape(self) -> None:
        self.client.http.payload = change_page(6, collection_id="other")  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ProctoringError, "invalid cursor page") as mismatch:
            await self.client.changes(COLLECTION, after=5)
        self.assertEqual(mismatch.exception.code, "invalid_change_page")

        self.client.http.payload = {"collection_id": COLLECTION, "items": "not-a-list", "next_cursor": 6}  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ProctoringError, "invalid page shape") as invalid:
            await self.client.changes(COLLECTION, after=5)
        self.assertEqual(invalid.exception.code, "invalid_change_page")

    async def test_changes_rejects_non_monotonic_or_uncovered_cursors(self) -> None:
        self.client.http.payload = change_page(6, 6, next_cursor=6)  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ProctoringError, "invalid event cursor"):
            await self.client.changes(COLLECTION, after=5)

        self.client.http.payload = change_page(8, next_cursor=7)  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ProctoringError, "invalid event cursor"):
            await self.client.changes(COLLECTION, after=5)

    async def test_changes_rejects_empty_page_that_advances_cursor(self) -> None:
        self.client.http.payload = change_page(next_cursor=6)  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ProctoringError, "invalid cursor page") as invalid:
            await self.client.changes(COLLECTION, after=5)
        self.assertEqual(invalid.exception.code, "invalid_change_page")

    async def test_watch_changes_yields_ordered_pages(self) -> None:
        socket = FakeWebSocket([json.dumps(change_page(6, 8)), json.dumps(change_page(11))])
        connection: dict[str, Any] = {}

        def connect(url: str, headers: dict[str, str]) -> FakeWebSocket:
            connection.update(url=url, headers=headers)
            return socket

        pages = [page async for page in self.client.watch_changes(COLLECTION, connect, after=5)]

        self.assertEqual([[item.cursor for item in page.items] for page in pages], [[6, 8], [11]])
        self.assertEqual(connection["headers"], {"Authorization": "Bearer host-token"})
        self.assertIn("after=5", connection["url"])

    async def test_watch_changes_rejects_non_monotonic_page_cursor(self) -> None:
        socket = FakeWebSocket([json.dumps(change_page(6)), json.dumps(change_page(6))])

        def connect(_url: str, _headers: dict[str, str]) -> FakeWebSocket:
            return socket

        iterator = self.client.watch_changes(COLLECTION, connect, after=5)
        first = await anext(iterator)
        self.assertEqual(first.items[0].cursor, 6)
        with self.assertRaisesRegex(ProctoringError, "invalid event cursor") as invalid:
            await anext(iterator)
        self.assertEqual(invalid.exception.code, "invalid_change_page")

    async def test_watch_changes_rejects_invalid_page_identity(self) -> None:
        socket = FakeWebSocket([json.dumps(change_page(6, collection_id="other"))])

        def connect(_url: str, _headers: dict[str, str]) -> FakeWebSocket:
            return socket

        with self.assertRaisesRegex(ProctoringError, "invalid cursor page") as invalid:
            _ = [page async for page in self.client.watch_changes(COLLECTION, connect, after=5)]
        self.assertEqual(invalid.exception.code, "invalid_change_page")


if __name__ == "__main__":
    unittest.main()
