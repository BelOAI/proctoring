import gzip
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import repack

from repack import BLANK, EXAMPLES, checked, configuration, digest, provision


class RepackTests(unittest.TestCase):
    def test_verified_input_requires_both_digests_and_the_exact_source(self):
        target = "linux-rpm"
        base = b"base" + BLANK
        compressed = gzip.compress(base)
        sha = "a" * 40
        name = repack.filename(target)
        report = dict(version=repack.VERSION, source_sha=sha, file=name,
                      sha256=digest(compressed), base_executable=digest(base))
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root/name).write_bytes(compressed)
            path = root/f"repack-{target}.json"
            path.write_text(json.dumps(report))
            repack.write_sums(root)
            self.assertEqual(repack.verified_input(target, root, sha), (base, report))
            path.write_text(json.dumps(report, indent=2))
            with self.assertRaisesRegex(ValueError, "checksum"):
                repack.verified_input(target, root, sha)
            for key in report:
                with self.subTest(key=key), self.assertRaises(ValueError):
                    path.write_text(json.dumps({**report, key: "wrong"}))
                    repack.write_sums(root)
                    repack.verified_input(target, root, sha)

    def test_failed_bundle_does_not_publish_partial_output(self):
        def fail(target, data, payload, out, report):
            out.mkdir()
            (out/"partial").write_bytes(b"unfinished")
            raise RuntimeError("bundler failed")

        with tempfile.TemporaryDirectory() as temp, patch.object(repack, "source_commit"), \
                patch.object(repack, "verified_input", return_value=(BLANK, {})), \
                patch.object(repack.sys, "platform", "linux"), patch.object(repack, "bundle", fail):
            out = Path(temp)/"dist"
            with self.assertRaisesRegex(RuntimeError, "bundler failed"):
                repack.package("linux-rpm", Path(temp), EXAMPLES/"alpha.json", out)
            self.assertEqual(list(Path(temp).iterdir()), [])

    def test_two_independent_profiles_only_change_the_reserved_bytes(self):
        raw = b"prefix"+BLANK+b"tail"
        results = []
        for profile in ("alpha", "beta"):
            payload = configuration(EXAMPLES/(profile+".json"))
            binary = provision(raw,payload)
            self.assertEqual(len(raw),len(binary))
            self.assertEqual(binary[:6]+binary[-4:],b"prefixtail")
            self.assertIn(payload,binary)
            with self.assertRaises(ValueError):
                provision(binary,payload)
            with self.assertRaises(ValueError):
                provision(raw+raw,payload)
            results.append(binary)
        self.assertNotEqual(*results)

    def test_rejects_unknown_fields_and_malformed_provider_metadata(self):
        data = json.loads((EXAMPLES/"alpha.json").read_text())
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)/"test.json"
            for invalid in [dict(client_secret="secret"),dict(schema_version=True),dict(schema_version=2),
                            dict(managed_linux=1),dict(display_name="issuer\u202e"),dict(claim_path="x..y"),
                            dict(api_base="https://api.example/v2"),dict(installation_id="../db"),
                            *[dict(issuer=url) for url in ("http://id.example","https://a@b.example",
                              "https://a.example/../id","https://a.example:99999","https://a.example/?url=b",
                              "https://a.example/#id","https://a.example\\id")]]:
                path.write_text(json.dumps(dict(data,**invalid)))
                with self.assertRaises(ValueError):
                    configuration(path)
            path.write_text('{"issuer":"a",'+json.dumps(data)[1:])
            with self.assertRaises(ValueError):
                configuration(path)

    def test_checksum_missing_duplicate_and_modified_input(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)
            (path/"bin").write_bytes(b"base")
            line = digest(b"base")+"  ./bin\n"
            for contents in ("",line+line,line.replace("bin","other")):
                (path/"SHA256SUMS").write_text(contents)
                with self.assertRaises(ValueError):
                    checked(path,"bin")
            (path/"SHA256SUMS").write_text(line)
            self.assertEqual(checked(path,"bin"),b"base")
            (path/"bin").write_bytes(b"other")
            with self.assertRaises(ValueError):
                checked(path,"bin")
