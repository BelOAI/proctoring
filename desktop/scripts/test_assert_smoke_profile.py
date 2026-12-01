from __future__ import annotations

import contextlib
import importlib.util
import io
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("assert_smoke_profile.py")
SPEC = importlib.util.spec_from_file_location("assert_smoke_profile", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
profile = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(profile)


class SmokeProfileTests(unittest.TestCase):
    def test_accepts_valid_schema_while_database_is_open_in_wal_mode(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            database = directory / profile.DATABASE
            connection = sqlite3.connect(database)
            self.addCleanup(connection.close)
            connection.execute("PRAGMA journal_mode=WAL")
            connection.executescript(
                "CREATE TABLE sessions(id TEXT PRIMARY KEY);"
                "CREATE TABLE outbox(id TEXT PRIMARY KEY);"
                "CREATE TABLE local_segments(object_id TEXT PRIMARY KEY);"
            )
            connection.commit()

            output = io.StringIO()
            with (
                patch.object(profile, "profile_dir", return_value=directory),
                contextlib.redirect_stdout(output),
            ):
                result = profile.main()

            self.assertEqual(result, 0, output.getvalue())
            self.assertIn("Verified isolated Tauri profile", output.getvalue())

    def test_rejects_an_empty_sqlite_database_without_client_schema(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            with contextlib.closing(sqlite3.connect(directory / profile.DATABASE)):
                pass
            error = io.StringIO()
            with (
                patch.object(profile, "profile_dir", return_value=directory),
                contextlib.redirect_stderr(error),
            ):
                result = profile.main()

            self.assertEqual(result, 1)
            self.assertIn("missing schema tables", error.getvalue())


if __name__ == "__main__":
    unittest.main()
