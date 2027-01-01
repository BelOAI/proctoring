"""Synthetic measurements exercise validation only. They carry no approval."""
import hashlib
import unittest

if __package__:
    from .pilot import TARGETS, validate
else:
    from pilot import TARGETS, validate


def measurements():
    source = "1" * 40
    data = {"source_sha": source, "installers": {}, "platforms": {}}
    for platform, targets in TARGETS.items():
        def sha(label):
            return hashlib.sha256((platform + label).encode()).hexdigest()

        data["installers"][platform] = sha("installer")
        data["platforms"][platform] = {
            "build": dict(source_sha=source, version="2.0.0", sha256=sha("input"), base_executable=sha("base")),
            "provisioning": dict(source_sha=source, target=sorted(targets)[0], version="2.0.0",
                                 input_sha256=sha("input"), base_executable=sha("base"),
                                 provisioned_executable=sha("ready"), configuration=sha("config"),
                                 unsigned_sha256=sha("unsigned")),
            "signing": dict(input_sha256=sha("unsigned"), output_sha256=sha("installer"),
                            signer_sha256=sha("identity"), signature_verified=True, notarization_verified=True),
            "clean_install": dict(package_sha256=sha("installer"), configuration=sha("config"),
                                  version="2.0.0", fresh_profile=True, os_trusted=True, launched=True,
                                  executable_sha256=sha("installed")),
            "update": dict(feed_sha256=sha("feed"), key_sha256=sha("key"), package_sha256=sha("download"),
                           download_sha256=sha("download"), from_version="1.0.0", restarted_version="2.0.0",
                           executable_sha256=sha("installed"), trusted_feed=True, signature_verified=True,
                           restarted=True, foreign_signature_rejected=True, altered_payload_rejected=True,
                           substituted_version_rejected=True, downgrade_rejected=True, queued_segments=2,
                           configuration=sha("config"), queue_before_sha256=sha("media"),
                           queue_after_sha256=sha("media")),
            "rollback": dict(mode="trusted_installer", from_version="2.0.0", approved_version="1.0.0",
                             restarted_version="1.0.0", approved_sha256=sha("rollback"),
                             installed_sha256=sha("rollback"), queue_after_sha256=sha("media"),
                             signature_verified=True, os_trusted=True, restarted=True, schema_compatible=True,
                             configuration=sha("config")),
        }
    return data


class PilotTests(unittest.TestCase):
    def test_verified_installer_or_newer_recovery(self):
        data = measurements()
        validate(data)
        data["platforms"]["windows-x64"]["rollback"].update(
            mode="forward_recovery", approved_version="2.0.1", restarted_version="2.0.1")
        validate(data)

    def test_incomplete_evidence(self):
        for platform in TARGETS:
            for field in ("installers", "platforms"):
                data = measurements()
                del data[field][platform]
                with self.subTest(platform=platform, field=field), self.assertRaises(ValueError):
                    validate(data)

    def test_consistent_but_unprovisioned_executable(self):
        data = measurements()
        platform = data["platforms"]["linux-x64"]
        for step in ("clean_install", "update"):
            platform[step]["executable_sha256"] = platform["build"]["base_executable"]
        with self.assertRaisesRegex(ValueError, "unprovisioned"):
            validate(data)

    def test_recovery_cannot_reuse_current_update_payload(self):
        data = measurements()
        platform = data["platforms"]["macos-arm64"]
        package = platform["update"]["download_sha256"]
        platform["rollback"].update(approved_sha256=package, installed_sha256=package)
        with self.assertRaisesRegex(ValueError, "recovery package"):
            validate(data)

    def test_mismatches_block_approval(self):
        for stage, key, value in [
            ("build", "source_sha", "a" * 40), ("provisioning", "target", "windows-nsis-x64"),
            ("provisioning", "base_executable", "a" * 64), ("signing", "input_sha256", "a" * 64),
            ("signing", "output_sha256", "a" * 64), ("signing", "notarization_verified", False),
            ("clean_install", "os_trusted", 1), ("clean_install", "fresh_profile", False),
            ("update", "configuration", "a" * 64), ("update", "from_version", "2.0.0"),
            ("update", "downgrade_rejected", False), ("update", "substituted_version_rejected", False),
            ("update", "queued_segments", True), ("update", "executable_sha256", "a" * 64),
            ("update", "foreign_signature_rejected", False), ("rollback", "queue_after_sha256", "a" * 64),
            ("rollback", "schema_compatible", False), ("rollback", "restarted", False),
            ("rollback", "mode", "forward_recovery"), ("rollback", "installed_sha256", "a" * 64),
        ]:
            data = measurements()
            data["platforms"]["macos-arm64"][stage][key] = value
            with self.subTest(stage=stage, key=key), self.assertRaises(ValueError):
                validate(data)


if __name__ == "__main__":
    unittest.main()
