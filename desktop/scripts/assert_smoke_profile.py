"""Assert that the CI-only Tauri app opened its isolated SQLite profile."""

from __future__ import annotations

import contextlib
import os
import sqlite3
import sys
import time
from pathlib import Path


IDENTIFIER = "com.beloai.proctoring.ci"
DATABASE = "proctoring.sqlite3"


def profile_dir() -> Path:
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
    deadline = time.monotonic() + 20
    while not database.is_file() and time.monotonic() < deadline:
        time.sleep(0.25)
    if not database.is_file():
        print(f"Tauri smoke profile database was not created: {database}", file=sys.stderr)
        if os.name == "nt":
            for root in (os.environ.get("APPDATA"), os.environ.get("LOCALAPPDATA")):
                if root and Path(root).is_dir():
                    try:
                        candidates = Path(root).rglob(DATABASE)
                        for candidate in candidates:
                            print(f"Found database at: {candidate}", file=sys.stderr)
                    except OSError as error:
                        print(f"Could not search {root}: {error}", file=sys.stderr)
        return 1
    try:
        with contextlib.closing(
            sqlite3.connect(f"{database.resolve().as_uri()}?mode=ro", uri=True)
        ) as connection:
            result = connection.execute("PRAGMA integrity_check").fetchone()
            tables = {
                row[0]
                for row in connection.execute(
                    "SELECT name FROM sqlite_master WHERE type='table'"
                )
            }
    except sqlite3.Error as error:
        print(f"Could not read Tauri smoke database: {error}", file=sys.stderr)
        return 1
    if result != ("ok",):
        print(f"Tauri smoke database integrity check failed: {result}", file=sys.stderr)
        return 1
    required_tables = {"sessions", "outbox", "local_segments"}
    missing_tables = required_tables - tables
    if missing_tables:
        print(
            f"Tauri smoke profile is missing schema tables {sorted(missing_tables)}: {database}",
            file=sys.stderr,
        )
        return 1
    print(f"Verified isolated Tauri profile and SQLite database: {database}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
