import base64
import hashlib
import tempfile
import unittest
from pathlib import Path

import httpx

from proctoring_sdk.client import EvidenceRegistration, ProctoringClient, ProctoringError


class UploadRelayTests(unittest.IsolatedAsyncioTestCase):
    def test_relay_requires_explicit_secure_url(self):
        direct = ProctoringClient("https://proctoring.example", "token")
        self.addAsyncCleanup(direct.aclose)
        self.assertEqual(direct.upload_transport, "direct")

        with self.assertRaises(ValueError):
            ProctoringClient("https://proctoring.example", "token", upload_transport="api_relay")
        with self.assertRaises(ValueError):
            ProctoringClient(
                "https://proctoring.example", "token", upload_transport="api_relay",
                relay_base_url="http://relay.example/v1",
            )
        with self.assertRaises(ValueError):
            ProctoringClient(
                "https://proctoring.example", "token", relay_base_url="https://relay.example/v1",
            )

    async def test_single_relay_upload_registers_opt_in_and_completes(self):
        content = b"relay bytes"
        content_md5 = base64.b64encode(hashlib.md5(content).digest()).decode("ascii")
        object_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        manifest = EvidenceRegistration(
            object_id=object_id,
            source_id="display:1",
            segment_index=0,
            started_at_ms=1_700_000_000_000,
            ended_at_ms=1_700_000_001_000,
            size_bytes=len(content),
            content_type="application/octet-stream",
            sha256=hashlib.sha256(content).hexdigest(),
            content_md5=content_md5,
        )
        requests = []

        async def handler(request: httpx.Request) -> httpx.Response:
            requests.append(request)
            if request.url.path.endswith("/evidence") and request.method == "POST":
                return httpx.Response(201, json={"object_id": object_id, "state": "uploading", "required_headers": {}})
            if request.url.path.endswith("/relay") and request.method == "PUT":
                return httpx.Response(204)
            if request.url.path.endswith("/complete") and request.method == "POST":
                return httpx.Response(200, json={
                    "object_id": object_id,
                    "state": "verified",
                    "size_bytes": len(content),
                    "sha256": manifest.sha256,
                    "verified_at": 1_700_000_001,
                    "media_validation_status": "pending",
                    "review_status": "pending",
                })
            raise AssertionError(f"unexpected request: {request.method} {request.url}")

        client = ProctoringClient(
            "https://proctoring.example", "host-token", upload_transport="api_relay",
            relay_base_url="https://upload.example/v1",
        )
        await client.http.aclose()
        client.http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
        try:
            with tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "relay-test.bin"
                path.write_bytes(content)
                receipt = await client.upload_evidence("session-1", "session-token", manifest, str(path))
        finally:
            await client.aclose()

        self.assertEqual(receipt.state, "verified")
        self.assertEqual(str(requests[0].url), "https://proctoring.example/v1/sessions/session-1/evidence?transport=api_relay")
        self.assertEqual(requests[1].url.host, "upload.example")
        self.assertEqual(requests[1].content, content)
        self.assertEqual(requests[1].headers["Authorization"], "Bearer session-token")
        self.assertEqual(str(requests[2].url), f"https://proctoring.example/v1/sessions/session-1/evidence/{object_id}/complete")

    async def test_oversized_single_relay_upload_is_rejected_before_registration(self):
        client = ProctoringClient(
            "https://proctoring.example", "host-token", upload_transport="api_relay",
            relay_base_url="https://upload.example/v1",
        )
        with self.assertRaises(ProctoringError) as error:
            await client.upload_evidence(
                "session-1", "session-token",
                EvidenceRegistration(
                    object_id="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                    source_id="display:1", segment_index=0, started_at_ms=1,
                    ended_at_ms=2, size_bytes=8 * 1024 * 1024 + 1,
                    content_type="application/octet-stream", sha256="a" * 64,
                    content_md5=base64.b64encode(hashlib.md5(b"unused").digest()).decode("ascii"),
                ),
                "unused.bin",
            )
        self.assertEqual(error.exception.code, "multipart_required")
        await client.aclose()


if __name__ == "__main__":
    unittest.main()
