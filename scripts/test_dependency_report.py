"""Do not equate missing package coverage with a clean runtime."""
import unittest

from dependency_report import COMPONENTS, image_report, image_summary


def fixture(packages, *vulns):
    return {
        "Metadata": {"OS": {"Family": "wolfi", "Name": "20230201"}, "ImageID": "sha256:" + "0"*64},
        "Results": [{"Class": "os-pkgs", "Packages": [{"Name": p, "Version": "1"} for p in packages],
                     "Vulnerabilities": list(vulns)}],
    }


MEDIA = ["glibc-2.44", "ffmpeg-9.1-libavcodec63", "ffmpeg-9.1-libavformat63", "ffmpeg-9.1-libavutil61"]
SERVER = MEDIA + ["ffmpeg-9.1"]
WORKER = MEDIA + ["tesseract", "tesseract-eng"]


class TestImageCoverage(unittest.TestCase):
    def test_no_inventory_or_missing_media_components(self):
        for image, packages in (("platform-entitlements", []), ("server", MEDIA),
                                ("analysis-worker", WORKER[:-1]), ("analysis-worker", ["libc6"])):
            with self.subTest(image=image, packages=packages), self.assertRaises(ValueError):
                image_report(image, fixture(packages))
        retired = fixture(SERVER)
        retired["Metadata"]["OS"]["EOSL"] = True
        with self.assertRaises(ValueError):
            image_report("server", retired)

    def test_same_abi_from_different_ffmpeg_versions(self):
        mixed = [p.replace("9.1-libavutil", "9.0-libavutil") for p in WORKER]
        with self.assertRaisesRegex(ValueError, "mixed FFmpeg"):
            image_report("analysis-worker", fixture(mixed))

    def test_complete_and_clean(self):
        images = {image: image_report(image, fixture(packages))
                  for image, packages in zip(COMPONENTS, (SERVER, WORKER, ["glibc-2.44"]))}
        self.assertEqual(image_summary(images), {"distinct": 0, "ids": [], "unfixed": 0, "fixable": 0})
        self.assertEqual(images["server"]["os_packages"], len(SERVER))
        with self.assertRaises(ValueError):
            image_summary({"server": images["server"]})

    def test_duplicate_ids_across_packages_and_images(self):
        critical = {"VulnerabilityID": "test-a", "Severity": "CRITICAL"}
        high = {"VulnerabilityID": "test-b", "Severity": "HIGH", "FixedVersion": "2"}
        low = {"VulnerabilityID": "test-c", "Severity": "LOW"}
        images = {
            "server": image_report("server", fixture(SERVER, critical, critical, low)),
            "analysis-worker": image_report("analysis-worker", fixture(WORKER, critical, high)),
            "platform-entitlements": image_report("platform-entitlements", fixture(["libc6"])),
        }
        self.assertEqual(image_summary(images),
                         dict(distinct=2, ids=["test-a", "test-b"], unfixed=3, fixable=1))
        self.assertEqual(images["server"]["findings"], 3)
        self.assertEqual(images["server"]["severity"]["LOW"], 1)
