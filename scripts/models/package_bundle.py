#!/usr/bin/env python3
"""Create a deterministic model bundle only after the manifest release gate passes."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import tarfile
import tempfile
from pathlib import Path
from typing import Any

from verify_manifest import (
    ManifestError,
    load_manifest,
    validate_release_gate,
    verify_artifacts,
)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_bundle(
    manifest_path: Path,
    artifact_root: Path,
    output_path: Path,
    source_date_epoch: int = 0,
) -> dict[str, Any]:
    manifest = load_manifest(manifest_path)
    validate_release_gate(manifest)
    verify_artifacts(manifest, artifact_root)
    root = artifact_root.resolve(strict=True)
    manifest_path = manifest_path.resolve(strict=True)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if output_path.exists():
        raise ManifestError(f"refusing to replace existing bundle: {output_path}")
    if source_date_epoch > 0xFFFFFFFF:
        raise ManifestError("source date epoch exceeds the deterministic gzip timestamp range")

    entries: list[tuple[str, Path]] = []
    for model in manifest["models"]:
        for artifact in model["artifacts"]:
            relative = Path(model["id"]) / artifact["name"]
            source = root / relative
            if not source.resolve(strict=True).is_relative_to(root):
                raise ManifestError(f"artifact escapes input root: {relative}")
            entries.append((f"models/{relative.as_posix()}", source))
    entries.append(("model-manifest.json", manifest_path))
    entries.sort(key=lambda item: item[0])

    checksums = "".join(f"{_sha256(path)}  {name}\n" for name, path in entries)
    bundle_metadata = {
        "schema_version": 1,
        "manifest_version": manifest["manifest_version"],
        "source_date_epoch": source_date_epoch,
        "files": [{"path": name, "sha256": _sha256(path)} for name, path in entries],
    }
    generated = {
        "SHA256SUMS": checksums.encode("ascii"),
        "bundle-metadata.json": (json.dumps(bundle_metadata, sort_keys=True, indent=2) + "\n").encode("utf-8"),
    }

    fd, temp_name = tempfile.mkstemp(prefix=".model-bundle-", dir=output_path.parent)
    os.close(fd)
    temp_path = Path(temp_name)
    try:
        with temp_path.open("wb") as raw:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=source_date_epoch) as compressed:
                with tarfile.open(fileobj=compressed, mode="w", format=tarfile.PAX_FORMAT) as archive:
                    for name, source in entries:
                        info = tarfile.TarInfo(name)
                        info.size = source.stat().st_size
                        info.mtime = source_date_epoch
                        info.uid = info.gid = 0
                        info.uname = info.gname = ""
                        info.mode = 0o644
                        with source.open("rb") as stream:
                            archive.addfile(info, stream)
                    for name, content in sorted(generated.items()):
                        info = tarfile.TarInfo(name)
                        info.size = len(content)
                        info.mtime = source_date_epoch
                        info.uid = info.gid = 0
                        info.uname = info.gname = ""
                        info.mode = 0o644
                        archive.addfile(info, io.BytesIO(content))
        temp_path.replace(output_path)
    except Exception:
        temp_path.unlink(missing_ok=True)
        raise
    return bundle_metadata


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, nargs="?", default=Path("docs/model-manifest.json"))
    parser.add_argument("--artifact-root", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--source-date-epoch", type=int, default=0)
    args = parser.parse_args(argv)
    try:
        if args.source_date_epoch < 0:
            raise ManifestError("source date epoch must be non-negative")
        metadata = build_bundle(args.manifest, args.artifact_root, args.output, args.source_date_epoch)
    except (ManifestError, OSError, tarfile.TarError) as error:
        parser.error(str(error))
    print(f"wrote {args.output} with {len(metadata['files'])} verified source files")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
