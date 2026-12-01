"""Assert that the CI-only Tauri app opened its isolated SQLite profile."""

from __future__ import annotations

import os
import sqlite3
import sys
from pathlib import Path


IDENTIFIER = "com.beloai.proctoring.smoke"
DATABASE = "proctoring.sqlite3"


def profile_dir() -> Path:
    test_profile = os.environ.get("PROCTORING_CI_DATA_DIR")
    if test_profile:
        return Path(test_profile)
    home = Path.home()
    if sys.platform == "darwin":
        return home / "Library" / "Application Support" / IDENTIFIER
    if os.name == "nt":
        roaming = Path(os.environ.get("APPDATA", home / "AppData" / "Roaming"))
        return roaming / IDENTIFIER
    return Path(os.environ.get("XDG_DATA_HOME", home / ".local" / "share")) / IDENTIFIER


def main() -> int:
    directory = profile_dir()
    database = directory / DATABASE
    if not database.is_file():
        print(f"Tauri smoke profile database was not created: {database}", file=sys.stderr)
        return 1
    if database.stat().st_size == 0:
        print(f"Tauri smoke profile database is empty: {database}", file=sys.stderr)
        return 1
    try:
        with sqlite3.connect(f"{database.resolve().as_uri()}?mode=ro", uri=True) as connection:
            result = connection.execute("PRAGMA integrity_check").fetchone()
    except sqlite3.Error as error:
        print(f"Could not read Tauri smoke database: {error}", file=sys.stderr)
        return 1
    if result != ("ok",):
        print(f"Tauri smoke database integrity check failed: {result}", file=sys.stderr)
        return 1
    print(f"Verified isolated Tauri profile and SQLite database: {database}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
