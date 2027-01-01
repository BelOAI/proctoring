"""Synthetic Actions records and lab responses. No external calls or credentials."""
from copy import deepcopy
from datetime import datetime, timezone
import io
import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch, MagicMock
import zipfile

from production import gate
from test_production_gate import sample, origin


def archive(name, payload):
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as z:
        z.writestr(name, gate.encode(payload))
    return out.getvalue()


def utc(seconds):
    return datetime.fromtimestamp(seconds, timezone.utc).isoformat()


class EvidenceBindingTests(unittest.TestCase):
    def setUp(self):
        self.now = int(time.time())
        self.candidate, self.data = sample()
        self.request = "444-1"
        self.receipts = origin(self.candidate, self.request)
        self.env = patch.dict(os.environ, GITHUB_SHA="1"*40, GITHUB_RUN_ID="222", GITHUB_RUN_ATTEMPT="3",
                              LAB_URL="https://lab.invalid", LAB_TOKEN="disposable")
        self.env.start()
        self.addCleanup(self.env.stop)

    def response(self, domain):
        return dict(gate.binding(self.candidate, domain, self.request), completed_at=int(time.time()),
                    result="pass", measurements=self.data[domain])

    def test_validate_original_attempt_and_immutable_receipts(self):
        repository = dict(full_name=gate.REPO, id=8)
        run = dict(id=444, run_attempt=1, event="workflow_dispatch", head_branch="main",
                   head_sha="2"*40, path=gate.WORKFLOW, status="completed", conclusion="success",
                   repository=repository, head_repository=repository)
        jobs, items, blobs = [], [], {}
        for i, (d, receipt) in enumerate(self.receipts.items(), 1):
            start = receipt["requested_at"]
            jobs.append(dict(name="start / " + d, conclusion="success", run_attempt=1, run_id=444,
                             started_at=utc(start-10), completed_at=utc(start+10)))
            blob = archive(d + ".json", receipt)
            blobs[f"{gate.ACTIONS}/artifacts/{i}/zip"] = blob
            items.append(dict(name=f"qualification-{d}-444-1", id=i, size_in_bytes=len(blob), expired=False,
                              digest="sha256:"+gate.digest(blob), workflow_run=dict(
                                  id=444, head_sha=run["head_sha"], repository_id=8, head_repository_id=8)))

        def pages(path, key):
            self.assertIn("/runs/444/", path)
            return jobs if key == "jobs" else items

        def collect():
            return gate.request_origin(self.candidate, self.request)

        with patch("scripts.release_ci_evidence.api", return_value=run), \
                patch("scripts.release_ci_evidence.pages", side_effect=pages), \
                patch("scripts.release_ci_evidence.gh", side_effect=blobs.__getitem__):
            self.assertEqual(collect(), self.receipts)
            for data, field, bad in (
                (run, "path", ".github/workflows/release.yml"), (run, "head_branch", "trial"),
                (run, "event", "push"), (run, "id", 333), (run, "conclusion", "failure"),
                (run, "run_attempt", 2), (run, "head_repository", {"full_name": "other/repo"}),
                (jobs[0], "name", "collect / workstations"), (jobs[0], "run_attempt", 2),
                (jobs[0], "conclusion", "skipped"), (jobs[0], "started_at", utc(self.now)),
                (items[0], "expired", True), (items[0], "digest", "sha256:"+"9"*64),
                (items[0]["workflow_run"], "head_sha", "4"*40),
                (self.candidate, "values_sha256", "a"*64),
            ):
                with self.subTest(field=field), patch.dict(data, {field: bad}), self.assertRaises(ValueError):
                    collect()
            with patch.object(gate, "policy_digest", return_value="f"*64), self.assertRaises(ValueError):
                collect()
            items.append(items[0])
            with self.assertRaises(ValueError):
                collect()

    def test_only_explicit_pending_can_poll(self):
        domain = "pilot"
        pending = dict(gate.binding(self.candidate, domain, self.request), status="pending")

        def reply(status, data, media="application/json"):
            response = MagicMock(status=status)
            response.getheader.return_value = media
            response.read.return_value = data if isinstance(data, bytes) else gate.encode(data)
            return response

        def exchange(wait="1"):
            return gate.exchange(self.candidate, domain, self.request, False, self.receipts[domain], wait)

        successful = reply(200, self.response(domain))
        waiting = reply(202, pending)
        with patch("http.client.HTTPSConnection") as http, patch("time.sleep") as sleep:
            http.return_value.getresponse.side_effect = [waiting, successful]
            report = exchange()
            self.assertEqual(report["domain"], domain)
            self.assertEqual(http.call_count, 2)
            sleep.assert_called_once()
            for call in http.return_value.request.call_args_list:
                self.assertEqual(call.args[:3], ("GET", "/v1/qualifications/444-1/pilot", None))
            for invalid in (reply(202, pending | {"request": "333-1"}), reply(202, pending | {"error": True}),
                            reply(202, pending | {"status": "failed"}), reply(200, pending),
                            reply(202, b'{"status":"pending","status":"failed"}'),
                            reply(200, self.response(domain), "text/html"), reply(302, pending),
                            reply(200, b"x"*1048577), reply(503, pending)):
                http.return_value.getresponse.side_effect = [invalid, successful]
                sleep.reset_mock()
                with self.assertRaises(ValueError):
                    exchange()
                sleep.assert_not_called()
            http.return_value.getresponse.side_effect = [waiting]
            with self.assertRaises(ValueError):
                exchange("0")
            with patch.dict(os.environ, LAB_URL="https://different.invalid"), self.assertRaises(ValueError):
                exchange()
            for wait in ("-1", "1.1", "271", " 3", ""):
                with self.assertRaises(ValueError):
                    exchange(wait)
            with self.assertRaises(ValueError):
                gate.wait_minutes("1", True)
            self.assertEqual(gate.wait_minutes("270", False), 270)
            clock = [0]
            sleep.side_effect = lambda seconds: clock.__setitem__(0, clock[0]+seconds)
            http.return_value.getresponse.side_effect = [waiting, waiting, successful]
            with patch("time.monotonic", side_effect=lambda: clock[0]), self.assertRaises(ValueError):
                exchange()
            self.assertEqual(clock[0], 60)

    def test_receipt_and_result_chronology(self):
        receipt = self.receipts["pilot"]
        for completed in (receipt["requested_at"]-1, self.now+100, True, float(self.now)):
            with self.assertRaises(ValueError):
                gate.validate_result(self.candidate, "pilot", self.request,
                                     self.response("pilot") | dict(completed_at=completed), receipt)
        for raw in (b'{"a":1,"a":1}', b'{"nested":[{"a":2,"a":3}]}', b'{"v":1e9999}', b'{"v":NaN}'):
            with self.assertRaises(ValueError):
                gate.decode(raw)

    def test_hosted_start_and_collect_bind_distinct_server_release(self):
        server = self.candidate["server"]
        server.update(source_sha="7"*40, run_id=43, repack={})
        self.candidate["server_run"] = 43
        data = self.data["staging"]
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ,
                GITHUB_REPOSITORY=gate.REPO, GITHUB_REF="refs/heads/main",
                GITHUB_EVENT_NAME="workflow_dispatch",
                GITHUB_WORKFLOW_REF=f"{gate.REPO}/{gate.WORKFLOW}@refs/heads/main",
                RESOLVED=gate.encode(self.candidate).decode(), ORIGIN="{}"), \
                patch("http.client.HTTPSConnection") as http:
            del os.environ["LAB_URL"], os.environ["LAB_TOKEN"]
            output, smoke = Path(tmp)/"staging.json", Path(tmp)/"smoke.json"
            args = ["--request", self.request, "--domain", "staging", "--output", str(output)]
            with patch("sys.argv", ["gate", "start", *args]), \
                    patch.dict(os.environ, GITHUB_RUN_ID="444", GITHUB_RUN_ATTEMPT="1"), \
                    patch("time.time", return_value=data["epoch"]-1):
                gate.main()
            receipt = gate.decode(output.read_bytes())
            self.assertEqual(receipt["source_sha"], server["source_sha"])
            self.assertNotIn("endpoint_sha256", receipt)
            self.assertNotIn("smoke", receipt)
            output.unlink()
            with patch("sys.argv", ["gate", "collect", *args, "--smoke", str(smoke)]), \
                    patch.dict(os.environ, ORIGIN=gate.encode({"staging": receipt}).decode()):
                with self.assertRaises(ValueError):
                    gate.main()
                # A valid report for the desktop source is not evidence for this server.
                smoke.write_bytes(gate.encode(data))
                with self.assertRaises(ValueError):
                    gate.main()
                self.assertFalse(output.exists())
                data["sha"] = server["source_sha"]
                smoke.write_bytes(gate.encode(data))
                gate.main()
            summary = gate.decode(output.read_bytes())
            self.assertEqual(summary["smoke"], data)
            self.assertEqual(summary["profile"], gate.staging.PROFILE)
            self.assertEqual(summary["measurements_sha256"], gate.digest(gate.encode(data)))
            http.assert_not_called()

    def test_reject_misattributed_or_replayed_hosted_artifacts(self):
        summary = gate.validate_result(self.candidate, "staging", self.request,
                                       self.response("staging"), self.receipts["staging"])
        blob = archive("staging.json", summary)
        sha = os.environ["GITHUB_SHA"]
        item = dict(name="qualification-staging-222-3", id=10, expired=False,
                    digest="sha256:" + gate.digest(blob), size_in_bytes=len(blob),
                    workflow_run=dict(id=222, head_sha=sha, repository_id=8, head_repository_id=8))
        job = dict(name="collect / staging", run_id=222, run_attempt=3, head_sha=sha, conclusion="success",
                   started_at=utc(summary["smoke"]["epoch"]-10), completed_at=utc(summary["completed_at"]+3))
        with patch.dict(os.environ, GITHUB_REPOSITORY_ID="8"), \
                patch("scripts.release_ci_evidence.pages", side_effect=lambda path, k: [job] if k == "jobs" else [item]), \
                patch("scripts.release_ci_evidence.gh", return_value=blob):
            gate.verify_hosted_origin(summary)
            for obj, key, bad in (
                (job, "name", "start / staging"), (job, "run_attempt", 2), (job, "head_sha", "9"*40),
                (job, "run_id", 444), (job, "conclusion", "skipped"),
                (job, "started_at", utc(summary["smoke"]["epoch"]+1)),
                (job, "completed_at", utc(summary["completed_at"]-1)),
                (item, "digest", "sha256:"+"9"*64), (item, "name", "qualification-staging-222-1"),
                (item["workflow_run"], "repository_id", 9), (summary, "policy_sha", "6"*40)
            ):
                with self.subTest(key=key), patch.dict(obj, {key: bad}), self.assertRaises(ValueError):
                    gate.verify_hosted_origin(summary)

    def test_publisher_tag_run_and_archive_must_match(self):
        repository = dict(full_name=gate.REPO, id=8)
        record = self.candidate["desktop"]
        run = dict(id=42, run_attempt=1, event="push", head_branch="v2.0.0", head_sha=record["source_sha"],
                   status="completed", conclusion="success", path=".github/workflows/release.yml",
                   repository=repository, head_repository=repository)
        blob = archive("publication.json", record)
        item = dict(name="publication-42-1", id=5, size_in_bytes=len(blob), expired=False,
                    digest="sha256:"+gate.digest(blob), workflow_run=dict(
                        id=42, head_sha=run["head_sha"], repository_id=8, head_repository_id=8))
        comparison = dict(status="ahead")
        with patch("scripts.release_ci_evidence.api",
                   side_effect=lambda path: comparison if "/compare/" in path else run), \
                patch("scripts.release_ci_evidence.pages", return_value=[item]), \
                patch("scripts.release_ci_evidence.gh", return_value=blob):
            self.assertEqual(gate.publication(42), record)
            for source, key, bad in ((run, "head_branch", "v2.0.1"), (run, "run_attempt", 2),
                                     (run, "path", ".github/workflows/server-release.yml"),
                                     (item["workflow_run"], "head_repository_id", 6),
                                     (comparison, "status", "diverged")):
                with patch.dict(source, {key: bad}), self.assertRaises(ValueError):
                    gate.publication(42)

    def test_start_command_writes_only_an_authenticated_receipt(self):
        domain = "pilot"
        accepted = dict(gate.binding(self.candidate, domain, self.request), status="accepted")
        response = MagicMock(status=202)
        response.getheader.return_value = "application/json"
        response.read.return_value = gate.encode(accepted)
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, GITHUB_REPOSITORY=gate.REPO,
                GITHUB_REF="refs/heads/main", GITHUB_EVENT_NAME="workflow_dispatch",
                GITHUB_WORKFLOW_REF=f"{gate.REPO}/{gate.WORKFLOW}@refs/heads/main",
                GITHUB_RUN_ID="444", GITHUB_RUN_ATTEMPT="1", ORIGIN="{}", WAIT_MINUTES="0",
                RESOLVED=gate.encode(self.candidate).decode()), patch("http.client.HTTPSConnection") as http:
            http.return_value.getresponse.return_value = response
            path = Path(tmp) / "pilot.json"
            with patch("sys.argv", ["gate", "start", "--request", self.request,
                                    "--domain", domain, "--output", str(path)]):
                with patch.dict(os.environ, GITHUB_RUN_ATTEMPT="2"), self.assertRaises(ValueError):
                    gate.main()
                self.assertFalse(path.exists())
                http.assert_not_called()
                gate.main()
                receipt = gate.decode(path.read_bytes())
                gate.validate_receipt(self.candidate, domain, self.request, receipt,
                                      gate.policy_digest(), int(time.time()))
                self.assertNotIn(b"disposable", path.read_bytes())
                self.assertNotIn(b"lab.invalid", path.read_bytes())
                self.assertNotIn("measurements", receipt)
                response.read.return_value = gate.encode(accepted | {"result": "pass"})
                with self.assertRaises(ValueError):
                    gate.main()

    def test_revalidate_sanitized_summaries_and_expiry(self):
        results = {d: gate.validate_result(self.candidate, d, self.request, self.response(d), r)
                   for d, r in self.receipts.items()}
        record = gate.approval(self.candidate, self.request, results, self.receipts)
        now = record["issued_at"]
        for field, bad in (("approval_run", 444), ("approval_attempt", True), ("policy_sha", "4"*40),
                           ("policy_sha256", "d"*64), ("expires_at", now+gate.DAY+1),
                           ("scope", "fra1-production-v1"), ("scope", "fra1-production-v2"), ("origin", {})):
            with self.subTest(field=field), self.assertRaises(ValueError):
                gate.validate_approval(record | {field: bad}, now)
        for field, bad in (("collection_run", 2), ("collection_attempt", 1), ("receipt_sha256", "e"*64),
                           ("completed_at", now+1), ("measurements_sha256", "0"*64),
                           ("completed_at", self.receipts["staging"]["requested_at"]-1)):
            changed = deepcopy(results)
            changed["staging"][field] = bad
            with self.subTest(field=field), self.assertRaises(ValueError):
                gate.validate_approval(record | {"evidence": changed}, now)
        with patch.dict(self.candidate["desktop"], run_id=43), self.assertRaises(ValueError):
            gate.validate_candidate(self.candidate)
        bad = deepcopy(record)
        staging = bad["evidence"]["staging"]
        staging["smoke"]["analysis"]["last_sample"]["verified"] -= 1
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            gate.validate_approval(bad, now)
        staging["measurements_sha256"] = gate.digest(gate.encode(staging["smoke"]))
        with self.assertRaisesRegex(ValueError, "Unreconciled"):
            gate.validate_approval(bad, now)
        with patch.dict(self.candidate["server"]["images"], server="ghcr.io/beloai/proctoring-server@sha256:"+"0"*64), \
                self.assertRaises(ValueError):
            gate.validate_candidate(self.candidate)
        with patch("time.time", return_value=now + 7 * gate.DAY), self.assertRaises(ValueError):
            gate.approval(self.candidate, self.request, results, self.receipts)
