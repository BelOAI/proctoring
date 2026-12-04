import unittest
from typing import Any

from proctoring_sdk.client import (
    LiveMediaConsentRequest,
    LiveMediaConsentReceipt,
    ProctoringClient,
)


class FakeResponse:
    def __init__(self, payload: Any = None, *, content: bytes = b"{}"):
        self.payload = payload
        self.content = content
        self.is_success = True

    def json(self) -> Any:
        return self.payload


class FakeHttp:
    def __init__(self) -> None:
        self.requests: list[tuple[str, str, dict[str, str], Any]] = []

    async def request(self, method: str, url: str, *, headers: dict[str, str], json: Any = None) -> FakeResponse:
        self.requests.append((method, url, headers, json))
        if url.endswith("/sessions/admit"):
            return FakeResponse({
                "session_id": "session-1",
                "credential": "session-credential",
                "recording_deadline": 1_800_000_000,
                "upload_deadline": 1_800_000_100,
                "capture_policy_version": 1,
            })
        if method == "POST":
            return FakeResponse({
                "session_id": "session-1",
                "source": "microphone",
                "policy_version": 3,
                "accepted_at_ms": 1_700_000_000_000,
            })
        return FakeResponse(content=b"")

    async def aclose(self) -> None:
        pass


class LiveMediaConsentTests(unittest.IsolatedAsyncioTestCase):
    async def test_admission_advertises_mandatory_support_only_when_enabled(self) -> None:
        client = ProctoringClient("https://proctoring.example", "host-token")
        fake = FakeHttp()
        await client.http.aclose()
        client.http = fake  # type: ignore[assignment]
        try:
            await client.admit("entitlement", "first")
            await client.admit("entitlement", "second", supports_required_live_viewing=True)
            self.assertNotIn("x-proctoring-live-policy", fake.requests[0][2])
            self.assertEqual(fake.requests[1][2]["x-proctoring-live-policy"], "1")
        finally:
            await client.aclose()

    async def test_consent_and_revocation_use_the_session_credential(self) -> None:
        client = ProctoringClient("https://proctoring.example", "host-token")
        fake = FakeHttp()
        client.http = fake  # type: ignore[assignment]
        try:
            receipt = await client.consent_live_media_source(
                "session-1",
                "participant-session-credential",
                LiveMediaConsentRequest(source="microphone", policy_version=3),
            )
            self.assertIsInstance(receipt, LiveMediaConsentReceipt)
            self.assertEqual(receipt.source, "microphone")
            self.assertEqual(receipt.policy_version, 3)
            method, url, headers, body = fake.requests[0]
            self.assertEqual(method, "POST")
            self.assertTrue(url.endswith("/sessions/session-1/live-view/consents"))
            self.assertEqual(headers["Authorization"], "Bearer participant-session-credential")
            self.assertEqual(body, {"source": "microphone", "policy_version": 3})

            await client.revoke_live_media_consent(
                "session-1", "microphone", "participant-session-credential"
            )
            method, url, headers, body = fake.requests[1]
            self.assertEqual(method, "DELETE")
            self.assertTrue(url.endswith("/sessions/session-1/live-view/consents/microphone"))
            self.assertEqual(headers["Authorization"], "Bearer participant-session-credential")
            self.assertIsNone(body)
        finally:
            await client.aclose()


if __name__ == "__main__":
    unittest.main()
