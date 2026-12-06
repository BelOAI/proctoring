from __future__ import annotations

import subprocess
import shlex
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
CHART = ROOT / "deploy" / "chart"
PINNER = ROOT / "scripts" / "pin-release-chart.py"


def helm_template(*args: str, chart: Path = CHART) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["helm", "template", "proctoring", str(chart), *args],
        check=False,
        capture_output=True,
        text=True,
    )


class ChartTemplateTests(unittest.TestCase):
    def test_default_chart_has_api_and_migration_job_but_optional_services_are_off(self):
        result = helm_template()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("kind: Deployment", result.stdout)
        self.assertIn("name: proctoring-migrate", result.stdout)
        self.assertIn("command: [proctoring-server, migrate]", result.stdout)
        self.assertIn("name: proctoring-server-secrets", result.stdout)
        self.assertIn("name: proctoring-migration-secrets", result.stdout)
        self.assertIn("name: SKIP_MIGRATIONS", result.stdout)
        self.assertNotIn("name: proctoring-analysis-worker", result.stdout)
        self.assertNotIn("name: proctoring-platform-entitlements", result.stdout)

    def test_optional_worker_entitlements_ingress_monitor_and_network_policy_render(self):
        result = helm_template(
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.models.existingClaim=proctoring-models",
            "--set", "platformEntitlements.enabled=true",
            "--set", "ingress.enabled=true",
            "--set", 'ingress.hosts[0].host=proctoring.example.test',
            "--set", 'ingress.hosts[0].paths[0].path=/',
            "--set", "metrics.enabled=true",
            "--set", "metrics.serviceMonitor.enabled=true",
            "--set", "networkPolicy.enabled=true",
            "--set", "networkPolicy.ingressNamespaces[0]=hydra",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("kind: StatefulSet", result.stdout)
        self.assertIn("name: proctoring-analysis-worker", result.stdout)
        self.assertIn("PROCTORING_ANALYSIS_WORKER_MODE", result.stdout)
        self.assertIn("kind: ServiceMonitor", result.stdout)
        self.assertIn("kind: Ingress", result.stdout)
        self.assertIn("proctoring.example.test", result.stdout)
        self.assertIn("kind: NetworkPolicy", result.stdout)
        self.assertIn("proctoring-platform-entitlements", result.stdout)
        self.assertIn("proctoring-platform-entitlements-secrets", result.stdout)
        self.assertIn("proctoring-platform-entitlements-migrate", result.stdout)
        self.assertIn("proctoring-platform-entitlements-migration-secrets", result.stdout)
        self.assertIn("volumeClaimTemplates:", result.stdout)
        self.assertIn("claimName: proctoring-models", result.stdout)
        self.assertIn("mountPath: \"/models\"", result.stdout)
        self.assertIn("readOnly: true", result.stdout)

    def test_worker_state_preparation_preserves_pending_results(self):
        rendered = helm_template("--set", "analysisWorker.enabled=true")
        self.assertEqual(rendered.returncode, 0, rendered.stderr)
        lines = rendered.stdout.splitlines()
        start = next(i for i, line in enumerate(lines)
                     if line.strip() == "root=/var/lib/proctoring-analysis")
        script_lines = []
        for line in lines[start:]:
            if not line.startswith("              "):
                break
            script_lines.append(line[14:])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script_lines[0] = "root=" + shlex.quote(str(root))
            script = "\n".join(script_lines)
            def prepare():
                return subprocess.run(["sh", "-ec", script], capture_output=True, text=True)
            database = root / "session-example.sqlite3"
            wal = root / "session-example.sqlite3-wal"
            database.write_bytes(b"unconfirmed database")
            wal.write_bytes(b"unconfirmed WAL")
            result = prepare()
            self.assertEqual(result.returncode, 0, result.stderr)
            state = root / "worker"
            self.assertEqual(state.stat().st_mode & 0o777, 0o700)
            self.assertEqual((state / database.name).read_bytes(), b"unconfirmed database")
            self.assertEqual((state / wal.name).read_bytes(), b"unconfirmed WAL")
            self.assertFalse(database.exists())
            self.assertFalse(wal.exists())
            self.assertEqual(prepare().returncode, 0)
            # Recover an interrupted migration where only the database moved.
            (state / wal.name).unlink()
            wal.write_bytes(b"remaining WAL")
            self.assertEqual(prepare().returncode, 0)
            self.assertEqual((state / wal.name).read_bytes(), b"remaining WAL")
            # Conflicting old/new copies must remain untouched.
            database.write_bytes(b"other pending database")
            self.assertNotEqual(prepare().returncode, 0)
            self.assertEqual(database.read_bytes(), b"other pending database")
            self.assertEqual((state / database.name).read_bytes(), b"unconfirmed database")

    def test_explicit_worker_state_path_disables_automatic_migration(self):
        rendered = helm_template(
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.extraEnv[0].name=PROCTORING_WORKER_STATE_DIR",
            "--set", "analysisWorker.extraEnv[0].value=/var/lib/proctoring-analysis/custom",
        )
        self.assertEqual(rendered.returncode, 0, rendered.stderr)
        self.assertNotIn("name: prepare-state", rendered.stdout)
        self.assertEqual(rendered.stdout.count("name: PROCTORING_WORKER_STATE_DIR"), 1)
        self.assertIn("/var/lib/proctoring-analysis/custom", rendered.stdout)

    def test_worker_concurrency_is_bounded_to_verified_serial_mode(self):
        result = helm_template(
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.concurrency=2",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("concurrency must be 1", result.stderr)

    def test_speech_overlap_requires_a_pinned_runtime(self):
        model = "analysisWorker.models.speechOverlap"
        options = (
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.models.existingClaim=proctoring-models",
            "--set", f"{model}.enabled=true",
            "--set", f"{model}.contract=overlap-probability-20ms-v1",
            "--set", f"{model}.id=approved-overlap",
            "--set-string", f"{model}.version=1",
            "--set", f"{model}.fileName=overlap.onnx",
            "--set", f"{model}.sha256=" + "a" * 64,
        )
        missing = helm_template(*options)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("runtimeSha256 pin", missing.stderr)
        provisioned = helm_template(
            *options,
            "--set", f"{model}.runtimeFileName=libonnxruntime.so",
            "--set", f"{model}.runtimeSha256=" + "b" * 64,
        )
        self.assertEqual(provisioned.returncode, 0, provisioned.stderr)
        self.assertIn('value: "/models/libonnxruntime.so"', provisioned.stdout)
        self.assertIn("PROCTORING_ONNXRUNTIME_LIBRARY_SHA256", provisioned.stdout)
        self.assertIn("PROCTORING_SPEECH_OVERLAP_MODEL_CONTRACT", provisioned.stdout)

    def test_service_monitor_requires_metrics(self):
        result = helm_template("--set", "metrics.serviceMonitor.enabled=true")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires metrics.enabled=true", result.stderr)

    def test_ingress_requires_a_host(self):
        result = helm_template("--set", "ingress.enabled=true")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires at least one ingress host", result.stderr)

    def test_migrations_cannot_be_disabled_with_runtime_ddl_disabled(self):
        result = helm_template("--set", "migrations.enabled=false")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("migrations.enabled must remain true", result.stderr)

    def test_migration_credentials_must_be_separate_from_runtime_credentials(self):
        result = helm_template(
            "--set", "migrations.existingSecret=proctoring-server-secrets",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("migrations.existingSecret must be separate", result.stderr)

    def test_platform_migration_credentials_must_be_separate_from_runtime(self):
        result = helm_template(
            "--set", "platformEntitlements.enabled=true",
            "--set", "platformEntitlements.migrations.existingSecret=proctoring-platform-entitlements-secrets",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("platformEntitlements.migrations.existingSecret must be separate", result.stderr)

    def test_enabled_model_requires_external_readonly_volume_and_sha_pin(self):
        missing_claim = helm_template(
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.models.whisper.enabled=true",
            "--set", "analysisWorker.models.whisper.id=approved-whisper",
            "--set", "analysisWorker.models.whisper.fileName=model.bin",
            "--set", "analysisWorker.models.whisper.sha256=" + "a" * 64,
        )
        self.assertNotEqual(missing_claim.returncode, 0)
        self.assertIn("existingClaim is required", missing_claim.stderr)

        missing_pin = helm_template(
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.models.existingClaim=proctoring-models",
            "--set", "analysisWorker.models.whisper.enabled=true",
            "--set", "analysisWorker.models.whisper.id=approved-whisper",
            "--set", "analysisWorker.models.whisper.fileName=../model.bin",
        )
        self.assertNotEqual(missing_pin.returncode, 0)
        self.assertIn("64-character SHA-256 pin", missing_pin.stderr)

        valid = helm_template(
            "--set", "analysisWorker.enabled=true",
            "--set", "analysisWorker.models.existingClaim=proctoring-models",
            "--set", "analysisWorker.models.whisper.enabled=true",
            "--set", "analysisWorker.models.whisper.id=approved-whisper",
            "--set", "analysisWorker.models.whisper.fileName=model.bin",
            "--set", "analysisWorker.models.whisper.sha256=" + "a" * 64,
        )
        self.assertEqual(valid.returncode, 0, valid.stderr)
        self.assertIn("PROCTORING_WHISPER_MODEL_SHA256", valid.stdout)
        self.assertIn("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", valid.stdout)
        self.assertIn("claimName: proctoring-models", valid.stdout)

    def test_release_pinner_pins_all_three_image_digests_and_rejects_mutable_fallbacks(self):
        with tempfile.TemporaryDirectory() as temp:
            copied = Path(temp) / "chart"
            subprocess.run(["cp", "-R", str(CHART), str(copied)], check=True)
            digests = [
                "sha256:" + "a" * 64,
                "sha256:" + "b" * 64,
                "sha256:" + "c" * 64,
            ]
            subprocess.run(
                ["python3", str(PINNER), str(copied), "BelOAI", *digests],
                check=True,
            )
            result = helm_template(
                "--set", "analysisWorker.enabled=true",
                "--set", "platformEntitlements.enabled=true",
                chart=copied,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            for digest in digests:
                self.assertIn(digest, result.stdout)
            self.assertIn("ghcr.io/beloai/proctoring-server@", result.stdout)

            invalid = helm_template(
                "--set", "analysisWorker.enabled=true",
                "--set", "images.analysisWorker.digest=",
                chart=copied,
            )
            self.assertNotEqual(invalid.returncode, 0)
            self.assertIn("analysisWorker.digest", invalid.stderr)


if __name__ == "__main__":
    unittest.main()
