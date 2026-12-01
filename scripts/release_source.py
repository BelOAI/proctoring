"""Preflight Git provenance for release source bundle commands."""

from __future__ import annotations

from collections.abc import Sequence
import subprocess
from pathlib import Path


def verify_source_checkout(
    repo_root: Path,
    expected_commit: str,
    included_paths: Sequence[str],
    excluded_dirs: Sequence[str] = (),
) -> None:
    """Require the bundle inputs to come from the claimed clean Git revision."""
    try:
        head = subprocess.run(
            ["git", "-C", str(repo_root), "rev-parse", "--verify", "HEAD"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()
        status = subprocess.run(
            [
                "git",
                "-C",
                str(repo_root),
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--",
                *included_paths,
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        ignored = subprocess.run(
            [
                "git",
                "-C",
                str(repo_root),
                "status",
                "--porcelain",
                "--ignored=matching",
                "--untracked-files=all",
                "--",
                *included_paths,
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError) as error:
        raise ValueError(f"cannot verify source checkout in {repo_root}: {error}") from error

    if head != expected_commit:
        raise ValueError(
            f"source commit mismatch: checkout HEAD is {head}, not {expected_commit}"
        )
    if status:
        changed = ", ".join(line[3:] for line in status.splitlines()[:10])
        raise ValueError(
            "bundle source paths have tracked or untracked changes: " + changed
        )
    unexpected_ignored = [
        line[3:]
        for line in ignored.splitlines()
        if line.startswith("!! ")
        and not set(Path(line[3:]).parts).intersection(excluded_dirs)
    ]
    if unexpected_ignored:
        raise ValueError(
            "bundle source paths contain ignored files that packaging would include: "
            + ", ".join(unexpected_ignored[:10])
        )
