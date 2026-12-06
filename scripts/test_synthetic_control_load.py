"""Focused safety regression tests for the synthetic load driver."""

from __future__ import annotations

import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from synthetic_control_load import http_json, load, parser, seconds_until_start, validate_api_target


class ScheduledStartTests(unittest.TestCase):
    def test_start_delay_uses_shared_timestamp(self):
        self.assertEqual(seconds_until_start(1_100, 1_099.75), 0.25)
        self.assertEqual(seconds_until_start(1_900, 1_000), 900)

    def test_missed_and_unbounded_start_times_fail(self):
        for start_at in (999, 1_000, 1_901, 10**400):
            with self.subTest(start_at=start_at), self.assertRaises(RuntimeError):
                seconds_until_start(start_at, 1_000)


class RedirectSinkHandler(BaseHTTPRequestHandler):
    requests_seen: list[str] = []

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler API
        self.requests_seen.append(self.headers.get("Authorization", ""))
        self.send_response(204)
        self.end_headers()

    def log_message(self, _format: str, *_args: object) -> None:
        return


class RedirectSourceHandler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802 - stdlib handler API
        self.send_response(307)
        self.send_header("Location", self.server.redirect_target)  # type: ignore[attr-defined]
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, _format: str, *_args: object) -> None:
        return


class SyntheticLoadSafetyTests(unittest.TestCase):
    def test_load_reads_host_allowlists_from_cli(self) -> None:
        args = parser().parse_args([
            "run",
            "--key-dir", "unused-test-keys",
            "--base-url", "https://proctoring-stage.example.test",
            "--allow-staging-target",
            "--allow-api-host", "proctoring-stage.example.test",
            "--allow-storage-host", "storage-stage.example.test",
        ])

        with self.assertRaisesRegex(RuntimeError, "media upload options require --media-fixture"):
            load(args)

    def test_authenticated_state_change_does_not_follow_redirect(self) -> None:
        RedirectSinkHandler.requests_seen = []
        sink = ThreadingHTTPServer(("127.0.0.1", 0), RedirectSinkHandler)
        sink_thread = threading.Thread(target=sink.serve_forever, daemon=True)
        sink_thread.start()
        source = ThreadingHTTPServer(("127.0.0.1", 0), RedirectSourceHandler)
        source.redirect_target = f"http://127.0.0.1:{sink.server_port}/capture"  # type: ignore[attr-defined]
        source_thread = threading.Thread(target=source.serve_forever, daemon=True)
        source_thread.start()
        try:
            status, _body, _elapsed = http_json(
                f"http://127.0.0.1:{source.server_port}/mutate",
                "POST",
                {"synthetic": True},
                "synthetic-bearer",
                2.0,
            )
            self.assertEqual(status, 307)
            self.assertEqual(RedirectSinkHandler.requests_seen, [])
        finally:
            source.shutdown()
            source.server_close()
            sink.shutdown()
            sink.server_close()

    def test_base_url_rejects_ambiguous_authority_and_suffixes(self) -> None:
        invalid_urls = (
            "http://user:secret@127.0.0.1:8080",
            "http://@127.0.0.1:8080",
            "http://127.0.0.1:bad",
            "http://127.0.0.1:8080?",
            "http://127.0.0.1:8080#",
            "http://127.0.0.1:8080/v1",
            "http://127.0.0.1%40evil.test:8080",
        )
        for url in invalid_urls:
            with self.subTest(url=url), self.assertRaises(RuntimeError):
                validate_api_target(url, True, False, [])

    def test_staging_requires_https_and_exact_allowlisted_host(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "HTTPS"):
            validate_api_target(
                "http://proctoring-stage.example.test",
                False,
                True,
                ["proctoring-stage.example.test"],
            )
        with self.assertRaisesRegex(RuntimeError, "exactly match"):
            validate_api_target(
                "https://proctoring-stage.example.test",
                False,
                True,
                ["other-stage.example.test"],
            )
        parsed, mode = validate_api_target(
            "https://PROCTORING-STAGE.example.test:8443",
            False,
            True,
            ["proctoring-stage.example.test"],
        )
        self.assertEqual(parsed.hostname, "proctoring-stage.example.test")
        self.assertEqual(mode, "staging_allowlisted")


if __name__ == "__main__":
    unittest.main()
