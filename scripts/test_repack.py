import json
from pathlib import Path
import tempfile
import unittest

from repack import BLANK, EXAMPLES, checked, configuration, digest, provision


class RepackTests(unittest.TestCase):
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
