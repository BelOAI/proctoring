"""Disposable fixtures for the production decision. Never calls an external lab."""
from argparse import Namespace
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch, MagicMock

from production import gate, publication
from production.test_models import report as model_report
from production.test_pilot import measurements, TARGETS
from test_production_measurements import deployment, hardware


def sample():
    pilot = measurements()
    systems = hardware()
    systems["installers"] = pilot["installers"]
    for platform, info in systems["platforms"].items():
        info["package_sha256"] = pilot["installers"]["linux-x64" if platform.startswith("linux") else platform]
    models = model_report()
    spec = dict(context="fixture-cluster", namespace="test", release="proctoring", server_run=42,
                desktop_run=42, values_sha256=gate.digest(b"values"), installers=pilot["installers"],
                enabled_models=models["enabled_models"], model_profile_sha256=gate.digest(gate.encode(models["profiles"])))
    inputs = {target: {k: p["build"][k] for k in ("sha256", "base_executable")}
              for platform, p in pilot["platforms"].items() for target in TARGETS[platform]}
    record = dict(version="2.0.0", source_sha=pilot["source_sha"], repack=inputs,
                  images={k: f"ghcr.io/beloai/proctoring-{k}@sha256:" + "a"*64 for k in gate.COMPONENTS},
                  chart_sha256=gate.digest(b"chart"))
    with patch.object(gate, "publication", return_value=record):
        candidate = gate.resolve(spec)
    return candidate, dict(staging=deployment(), workstations=systems, pilot=pilot, models=models)


class ProductionGateTests(unittest.TestCase):
    def setUp(self):
        self.candidate, self.data = sample()
        self.request = "444-1"
        env = patch.dict(os.environ, GITHUB_SHA="1"*40, GITHUB_RUN_ID="222", GITHUB_RUN_ATTEMPT="3",
                         LAB_URL="https://lab.invalid", LAB_TOKEN="fake")
        env.start()
        self.addCleanup(env.stop)

    def lab(self, domain):
        return dict(gate.binding(self.candidate, domain, self.request),
                    completed_at=int(time.time()), result="pass", measurements=self.data[domain])

    def validate(self, domain, report):
        return gate.validate_result(self.candidate, domain, self.request, report)

    def test_required_reports_and_pins(self):
        results = {d: self.validate(d, self.lab(d)) for d in gate.DOMAINS}
        gate.approval(self.candidate, self.request, results)
        for domain in gate.DOMAINS:
            missing = {k: v for k, v in results.items() if k != domain}
            with self.assertRaises(ValueError):
                gate.approval(self.candidate, self.request, missing)
            for change in (dict(candidate_sha256="b"*64), dict(request="444-2"),
                           dict(completed_at=0), dict(result="pending")):
                with self.assertRaises(ValueError):
                    self.validate(domain, self.lab(domain) | change)
        self.candidate["model_profile_sha256"] = "e"*64
        with self.assertRaises(ValueError):
            self.validate("models", self.lab("models"))
        self.candidate["desktop"]["repack"].clear()
        with self.assertRaises(ValueError):
            self.validate("pilot", self.lab("pilot"))

    def test_disabled_detector_requires_no_model_approval(self):
        self.candidate["enabled_models"] = {}
        self.candidate.pop("model_profile_sha256")
        domains = gate.domains(self.candidate)
        self.assertEqual(domains, ["workstations", "staging", "pilot"])
        results = {d: self.validate(d, self.lab(d)) for d in domains}
        gate.approval(self.candidate, self.request, results)

    def test_start_never_creates_evidence_and_redirects_are_rejected(self):
        response = MagicMock()
        response.status = 202
        response.read.return_value = gate.encode(self.lab("staging") | {"status": "accepted"})
        with patch("http.client.HTTPSConnection") as conn:
            conn.return_value.getresponse.return_value = response
            self.assertIsNone(gate.exchange(self.candidate, "staging", self.request, True))
            for response.status in (202, 302, 503):
                with self.assertRaises(ValueError):
                    gate.exchange(self.candidate, "staging", self.request, False)
            response.status = 200
            result = gate.exchange(self.candidate, "staging", self.request, False)
            self.assertNotIn("measurements", result)
        with patch.dict(os.environ, LAB_URL="http://lab.invalid"), self.assertRaises(ValueError):
            gate.exchange(self.candidate, "staging", self.request, True)

    def test_only_approved_images_and_models(self):
        def rendered(name):
            return [{"kind": "Deployment", "spec": {"template": {"spec": {"containers": [{"name": "server", "image": name}]}}}}]
        image = self.candidate["server"]["images"]["server"]
        gate.check_render(self.candidate, rendered(image))
        for invalid in ([], rendered("new:tag"), rendered(image)+rendered("other:tag")):
            with self.assertRaises(ValueError):
                gate.check_render(self.candidate, invalid)
        obj = rendered(image)
        obj[0]["spec"]["template"]["spec"]["containers"][0]["env"] = [
            {"name": "PROCTORING_WHISPER_MODEL_SHA256", "value": "9"*64}]
        with self.assertRaises(ValueError):
            gate.check_render(self.candidate, obj)

        container = obj[0]["spec"]["template"]["spec"]["containers"][0]
        container["env"] = [{"name": "PROCTORING_WHISPER_MODEL_PATH", "value": "/models/test"}]
        with self.assertRaises(ValueError):
            gate.check_render(self.candidate, obj)
        self.candidate["enabled_models"]["whisper"] = "d"*64
        container["env"].append({"name": "PROCTORING_WHISPER_MODEL_SHA256", "value": "d"*64})
        gate.check_render(self.candidate, obj)
        container["image"] = self.candidate["server"]["images"]["analysis-worker"]
        with self.assertRaises(ValueError):
            gate.check_render(self.candidate, obj)

    def test_publisher_records(self):
        source = os.environ["GITHUB_SHA"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root/"proctoring-2.0.0.tgz").write_bytes(b"chart")
            server = self.candidate["server"]
            payload = dict(source_sha=source, version="2.0.0", ghcr_promotion_verified=True,
                           images={k: {"reference": v} for k, v in server["images"].items()})
            (root/"manifest.json").write_bytes(gate.encode(payload))
            result = publication.record(root, True)
            self.assertEqual(result["images"], server["images"])
            self.assertEqual(result["chart_sha256"], server["chart_sha256"])
            self.assertEqual(result["repack"], {})
            inputs = [dict(v, file=f"repack-{k}-2.0.0.bin.gz", version="2.0.0", source_sha=source)
                      for k, v in server["repack"].items()]
            build = dict(version="2.0.0", source_commit=source, github_actions={"source_sha": source},
                         repack={"inputs": inputs})
            for k, v in server["images"].items():
                prefix = "container" if k == "server" else k.replace("-", "_")
                build[prefix+"_image"], build[prefix+"_digest"] = v.split("@")
            (root/"build-manifest.json").write_bytes(gate.encode(build))
            self.assertEqual(publication.record(root, False), result | {"repack": server["repack"]})
            inputs.pop()
            (root/"build-manifest.json").write_bytes(gate.encode(build))
            with self.assertRaises(ValueError):
                publication.record(root, False)

    def test_fra1_stops_before_migration_or_deploy(self):
        script = Path(__file__).resolve().parents[1]/"examples/docs/fra1-release"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root/"chart").write_bytes(b"chart")
            (root/"values").write_bytes(b"values")
            for name in ("helm", "kubectl"):
                (root/name).write_text('#!/bin/sh\ntouch "$MARKER"\nexit 42\n')
                (root/name).chmod(0o700)
            env = dict(PATH=tmp+":"+os.environ["PATH"], MARKER=str(root/"called"),
                       KUBE_CONTEXT="fixture-cluster", CHART_PACKAGE=str(root/"chart"),
                       CHART_SHA256=gate.digest(b"chart"), VALUES_FILE=str(root/"values"))
            for operation in ("migrate", "deploy"):
                for extra in ({}, dict(APPROVAL_FILE=str(root/"values"), APPROVAL_PUBLIC_KEY=str(root/"key"))):
                    result = subprocess.run(["bash", script, operation], env=env | extra, capture_output=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(b"approval" if not extra else b".sig", result.stderr)
                    self.assertFalse((root/"called").exists())

    def test_offline_deployment_refuses_tampering_expiry_and_wrong_target(self):
        results = {d: self.validate(d, self.lab(d)) for d in gate.DOMAINS}
        record = gate.approval(self.candidate, self.request, results)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            key, pub, output = root/"fixture.pem", root/"public.pem", root/"approval.json"
            subprocess.run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt",
                            "ec_paramgen_curve:P-256", "-out", key], check=True)
            subprocess.run(["openssl", "pkey", "-in", key, "-pubout", "-out", pub], check=True)
            (root/"chart").write_bytes(b"chart")
            (root/"values").write_bytes(b"values")
            args = Namespace(chart=root/"chart", values=root/"values", context="fixture-cluster",
                             namespace="test", release="proctoring", rendered=None)
            with patch.dict(os.environ, APPROVAL_KEY_PEM=key.read_text(), APPROVAL_FILE=str(output),
                            APPROVAL_PUBLIC_KEY=str(pub)):
                gate.seal(output, record)
                gate.verify_deploy(args)
                for attr in ("context", "release", "namespace", "values"):
                    wrong = deepcopy(args)
                    setattr(wrong, attr, root/"chart" if attr == "values" else "other")
                    with self.assertRaises(ValueError):
                        gate.verify_deploy(wrong)
                output.write_bytes(output.read_bytes()+b" ")
                with self.assertRaises(subprocess.CalledProcessError):
                    gate.verify_deploy(args)
                gate.seal(output, record | {"expires_at": 1})
                with self.assertRaises(ValueError):
                    gate.verify_deploy(args)
