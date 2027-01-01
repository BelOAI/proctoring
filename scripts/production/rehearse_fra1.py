"""Exercise the FRA1 helper against a local package and disposable approval.

Run from the repository root with PYTHONPATH=scripts python3 -m unittest
production.rehearse_fra1 -v. No credentials, real kubectl or cluster are used.
"""
from copy import deepcopy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import yaml

from production import gate
from test_production_gate import origin, sample


ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "examples/docs/fra1-release"
RENDER = ["template", "dry-run"]


def package(root, server):
    chart = shutil.copytree(ROOT / "deploy/chart", root / "chart")
    images = {k: f"ghcr.io/beloai/proctoring-{k}@sha256:{gate.digest(k.encode())}"
              for k in gate.COMPONENTS}
    pins = [images[k].split("@")[1] for k in ("server", "analysis-worker", "platform-entitlements")]
    subprocess.run([sys.executable, ROOT / "scripts/pin-release-chart.py", chart, "BelOAI", *pins],
                   check=True)
    subprocess.run(["helm", "package", chart, "--destination", root, "--version", server["version"],
                    "--app-version", server["version"]], check=True, env={
                        "HOME": str(root), "PATH": os.environ["PATH"], "KUBECONFIG": os.devnull})
    archive, = root.glob("*.tgz")
    server.update(images=images, chart_sha256=gate.digest(archive.read_bytes()))
    return archive


def configure_models(candidate, data):
    overlap = gate.digest(b"synthetic speech overlap")
    for group in ("enabled_models", "profiles", "measurements"):
        fixture = data[group].pop("fixture")
        data[group] = {"whisper": fixture, "speech-overlap": deepcopy(fixture)}
    for group in ("profiles", "measurements"):
        data[group]["speech-overlap"]["model_sha256"] = overlap
    data["enabled_models"]["speech-overlap"] = overlap
    candidate.update(enabled_models=data["enabled_models"],
                     model_profile_sha256=gate.digest(gate.encode(data["profiles"])))
    return dict(existingClaim="fixture-models",
                whisper=dict(enabled=True, id="fixture", fileName="whisper.bin", sha256="d" * 64),
                speechOverlap=dict(enabled=True, id="fixture", version="1.0", fileName="overlap.onnx",
                                   sha256=overlap, contract="overlap-probability-20ms-v1",
                                   runtimeFileName="libonnxruntime.so", runtimeSha256="c" * 64))


def keypair(public):
    private = subprocess.check_output(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt",
                                       "ec_paramgen_curve:P-256"])
    subprocess.run(["openssl", "pkey", "-pubout", "-out", public], input=private, check=True)
    return private.decode()


class RolloutRehearsal(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.jobs = self.root / "jobs"
        self.jobs.mkdir()
        self.approval = self.root / "approval.json"
        self.values = self.root / "values.yaml"
        self.candidate, self.data = sample()
        server = self.candidate["server"]
        chart = package(self.root, server)
        self.candidate["desktop"] = deepcopy(server)
        models = configure_models(self.candidate, self.data["models"])
        self.settings = dict(
            gateway=dict(enabled=True, hostname="gateway.invalid", clusterIssuer="fixture"),
            oidc=dict(issuer="https://id.invalid", audience="fixture", jwksUrl="https://id.invalid/jwks"),
            analysisWorker=dict(enabled=True, models=models), platformEntitlements=dict(enabled=True))
        public = self.root / "trusted.pem"
        self.private = keypair(public)

        # The helper receives no runner environment, cluster tools or network clients.
        tools = self.root / "bin"
        tools.mkdir()
        for name in ("bash", "cp", "rm", "dirname", "mktemp", "sha256sum", "openssl", "jq"):
            (tools / name).symlink_to(shutil.which(name))
        (tools / "python3").symlink_to(sys.executable)
        for name in ("helm", "kubectl", "curl"):
            shim = tools / name
            shutil.copyfile(Path(__file__).with_name("rehearse_commands.py"), shim)
            shim.chmod(0o700)
        self.env = dict(PATH=str(tools), HOME=str(self.root), TMPDIR=str(self.root),
                        PYTHONPATH=str(Path(yaml.__file__).resolve().parents[1]),
                        REAL_HELM=shutil.which("helm"), KUBECONFIG=os.devnull,
                        KUBE_CONTEXT=self.candidate["context"], NAMESPACE=self.candidate["namespace"],
                        RELEASE_NAME=self.candidate["release"], CHART_PACKAGE=str(chart),
                        CHART_SHA256=server["chart_sha256"], VALUES_FILE=str(self.values),
                        APPROVAL_FILE=str(self.approval), APPROVAL_PUBLIC_KEY=str(public))
        self.approve(self.settings)

    def approve(self, settings):
        self.values.write_text(yaml.safe_dump(settings))
        self.candidate["values_sha256"] = gate.digest(self.values.read_bytes())
        request = "444-1"
        with patch.dict(os.environ, GITHUB_SHA="1"*40, GITHUB_RUN_ID="222", GITHUB_RUN_ATTEMPT="3",
                        APPROVAL_KEY_PEM=self.private):
            receipts = origin(self.candidate, request)
            results = {}
            for domain in gate.DOMAINS:
                report = dict(gate.binding(self.candidate, domain, request), result="pass",
                              measurements=self.data[domain], completed_at=int(time.time()))
                results[domain] = gate.validate_result(self.candidate, domain, request, report,
                                                       receipts[domain])
            self.record = gate.approval(self.candidate, request, results, receipts)
            gate.seal(self.approval, self.record)

    def invoke(self, action, error=None, **extra):
        events = self.root / "events"
        events.write_text("")
        result = subprocess.run(["bash", HELPER, action], cwd=self.root, env=self.env | extra,
                                capture_output=True, text=True, timeout=30)
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, action)
            self.assertIn(error, result.stderr)
        return events.read_text().splitlines()

    def test_migrate_retry_and_deploy(self):
        blocked = self.invoke("deploy", "Migration incomplete")
        events = self.invoke("migrate")
        objects = json.loads((self.root / "rendered.json").read_text())
        self.assertTrue({"StatefulSet", "Deployment", "ListenerSet", "Certificate", "HTTPRoute"}
                        <= {o["kind"] for o in objects})
        hooks = [o for o in objects if o["kind"] == "Job"]
        self.assertEqual(len(hooks), 2)
        migrations = {
            "proctoring-migrate": ("proctoring-server", "proctoring-migration-secrets"),
            "proctoring-platform-entitlements-migrate": ("proctoring-platform-entitlements",
                                                         "proctoring-platform-entitlements-migration-secrets"),
        }
        self.assertEqual({h["metadata"]["name"] for h in hooks}, set(migrations))
        created, retry, deploy = [], [], []
        for hook in hooks:
            executable, secret = migrations[hook["metadata"]["name"]]
            container, = hook["spec"]["template"]["spec"]["containers"]
            self.assertEqual(container["command"], [executable, "migrate"])
            self.assertEqual(container["envFrom"], [dict(secretRef=dict(name=secret))])
            # Independently reproduce the name based on the original Helm job, including hook metadata.
            canonical = subprocess.check_output(["jq", "-Sc", "."], input=gate.encode(hook))
            name = hook["metadata"]["name"] + "-" + gate.digest(canonical)[:12]
            expected = deepcopy(hook)
            expected["metadata"]["name"] = name
            del expected["metadata"]["annotations"]
            expected["spec"]["ttlSecondsAfterFinished"] = 604800
            self.assertEqual(json.loads((self.jobs / name).read_text()), expected)
            done = ["wait " + name, "logs " + name]
            created.extend(["get " + name, "create " + name, *done])
            retry.extend(["get " + name, *done])
            deploy.extend(done)
        self.assertEqual(blocked, RENDER + deploy[:1])
        self.assertEqual(events, RENDER + created)
        self.assertEqual(self.invoke("migrate"), RENDER + retry)
        last = deploy[-1].split()[1]
        self.assertEqual(self.invoke("deploy", "Migration incomplete", FAIL_JOB=last),
                         RENDER + deploy[:-1])
        self.assertEqual(self.invoke("deploy"), RENDER + deploy + ["upgrade", "rollout", "history", "health"])
        self.assertEqual(self.invoke("deploy", "CalledProcessError", REPLACE_APPROVAL_AFTER=last),
                         RENDER + deploy)
        # A partially migrated cluster must not start the next job after approval changes.
        self.approve(self.settings)
        (self.jobs / last).unlink()
        first = deploy[0].split()[1]
        self.assertEqual(self.invoke("migrate", "CalledProcessError", REPLACE_APPROVAL_AFTER=first),
                         RENDER + retry[:-2])
        self.assertFalse((self.jobs / last).exists())

    def test_refuse_before_render(self):
        wrong_key = self.root / "other.pem"
        keypair(wrong_key)
        for action in ("migrate", "deploy"):
            for overrides, message in [
                (dict(CI="true"), "manually from FRA1"),
                (dict(GITHUB_ACTIONS="true"), "manually from FRA1"),
                (dict(APPROVAL_FILE=""), "signed production approval"),
                (dict(APPROVAL_PUBLIC_KEY=str(wrong_key)), "CalledProcessError"),
                (dict(KUBE_CONTEXT="other"), "Unapproved context"),
                (dict(NAMESPACE="other"), "Unapproved namespace"),
                (dict(RELEASE_NAME="other"), "Unapproved release"),
                (dict(CHART_SHA256="9"*64), "Chart checksum mismatch"),
                (dict(VALUES_FILE=self.env["CHART_PACKAGE"]), "Unapproved chart or configuration"),
                (dict(CHART_PACKAGE=str(self.values), CHART_SHA256=self.candidate["values_sha256"]),
                 "Unapproved chart or configuration"),
            ]:
                with self.subTest(action=action, overrides=overrides):
                    self.assertEqual(self.invoke(action, message, **overrides), [])
        self.approval.write_bytes(self.approval.read_bytes() + b" ")
        self.assertEqual(self.invoke("migrate", "CalledProcessError"), [])
        with patch.dict(os.environ, APPROVAL_KEY_PEM=self.private):
            gate.seal(self.approval, self.record | {"expires_at": 1})
        self.assertEqual(self.invoke("deploy", "expired approval"), [])

    def test_offline_helper_rechecks_signed_hosted_results(self):
        changed = deepcopy(self.record)
        summary = changed["evidence"]["staging"]
        summary["smoke"]["decoded"] = 0
        summary["measurements_sha256"] = gate.digest(gate.encode(summary["smoke"]))
        with patch.dict(os.environ, APPROVAL_KEY_PEM=self.private):
            gate.seal(self.approval, changed)
            self.assertEqual(self.invoke("migrate", "Incomplete live or upload observations"), [])
            gate.seal(self.approval, self.record | {"scope": "fra1-production-v2"})
            self.assertEqual(self.invoke("deploy", "Invalid approval scope"), [])

    def test_refuse_signed_settings_inconsistent_with_approved_pins(self):
        # Even exact file hashes cannot authorize different services or detector bytes.
        for override, message in [
            (dict(image=dict(digest="sha256:" + "a"*64)), "Rendered image differs"),
            (dict(images=dict(analysisWorker=dict(digest="sha256:" + "b"*64))), "Rendered image differs"),
            (dict(images=dict(platformEntitlements=dict(digest="sha256:" + "c"*64))), "Rendered image differs"),
            (dict(analysisWorker=dict(enabled=True, models=dict(self.settings["analysisWorker"]["models"],
                  whisper=dict(enabled=True, id="fixture", fileName="whisper.bin", sha256="f"*64)))),
             "Model has no approval"),
        ]:
            self.approve(self.settings | override)
            for action in ("migrate", "deploy"):
                with self.subTest(action=action, override=override):
                    self.assertEqual(self.invoke(action, message), RENDER)
        self.assertEqual(list(self.jobs.iterdir()), [])
