#!/usr/bin/env python3
"""Create a deterministic, versioned Tauri desktop toolkit source bundle."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import re
import shutil
import tarfile
import tempfile
from pathlib import Path
from release_source import verify_source_checkout


ROOT = Path(__file__).resolve().parents[1]
VERSION_RE = re.compile(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?\Z")
COMMIT_RE = re.compile(r"[0-9a-f]{40}\Z")
TREE_PATHS = (
    "LICENSE",
    "docs/fmp4-v1.md",
    "desktop/src-tauri",
    "desktop/native",
    "desktop/src",
    "desktop/scripts",
    "desktop/package.json",
    "desktop/package-lock.json",
    "desktop/tsconfig.json",
    "desktop/vite.config.ts",
    "desktop/index.html",
    "desktop/README.md",
    "scripts/verify_desktop_toolkit.py",
    "crates/contracts",
    "crates/client-core",
    "crates/analysis-runtime",
)
CORE_CRATES = (
    "crates/contracts",
    "crates/client-core",
    "crates/analysis-runtime",
)
EXCLUDED_DIRS = {".git", ".build", "node_modules", "target", "dist", "__pycache__"}
SOURCE_PATHS = (
    *TREE_PATHS,
    "Cargo.toml",
    "scripts/package-desktop-toolkit.py",
    "scripts/release_source.py",
)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def normalized_tar_info(path: Path, archive_path: str) -> tarfile.TarInfo:
    info = tarfile.TarInfo(archive_path)
    data_size = path.stat().st_size
    info.size = data_size
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.mode = 0o755 if path.suffix in {".sh", ".py"} else 0o644
    return info


def set_workspace_members(manifest: str) -> str:
    members = json.dumps(list(CORE_CRATES))
    updated, count = re.subn(
        r"(?m)^members\s*=\s*\[[^\n]*\]$",
        f"members = {members}",
        manifest,
        count=1,
    )
    if count != 1:
        raise ValueError("workspace manifest must contain a single-line members list")
    return updated


def set_toml_section_value(text: str, section_name: str, key: str, value: str) -> str:
    lines = text.splitlines()
    section = ""
    updated = 0
    for index, line in enumerate(lines):
        if line.startswith("["):
            section = line
        if section == section_name and re.match(rf"^{re.escape(key)}\s*=", line):
            lines[index] = f"{key} = {json.dumps(value)}"
            updated += 1
    if updated != 1:
        raise ValueError(f"expected exactly one {key} in {section_name}, found {updated}")
    return "\n".join(lines) + "\n"


def set_package_manifest_version(path: Path, version: str) -> None:
    text = path.read_text(encoding="utf-8")
    path.write_text(set_toml_section_value(text, "[package]", "version", version), encoding="utf-8")


def stamp_local_cargo_lock(lock_path: Path, version: str) -> None:
    names = "|".join(
        (
            "proctoring-analysis-runtime",
            "proctoring-client-core",
            "proctoring-contracts",
            "proctoring-desktop",
            "proctoring-linux-capture",
            "proctoring-windows-capture",
        )
    )
    text = lock_path.read_text(encoding="utf-8")
    updated, count = re.subn(
        rf'(?m)(^\[\[package\]\]\nname = "(?:{names})"\nversion = ")[^"]+(")',
        lambda match: match.group(1) + version + match.group(2),
        text,
    )
    if count == 0:
        raise ValueError(f"no first-party toolkit packages found in {lock_path}")
    lock_path.write_text(updated, encoding="utf-8")


def set_desktop_version(staging: Path, version: str) -> None:
    root_manifest_path = staging / "Cargo.toml"
    root_manifest = root_manifest_path.read_text(encoding="utf-8")
    root_manifest = set_toml_section_value(root_manifest, "[workspace.package]", "version", version)
    root_manifest, dependency_count = re.subn(
        r'(?m)^(proctoring-contracts\s*=\s*\{[^\n]*version\s*=\s*)"[^"]+"',
        lambda match: match.group(1) + json.dumps(version),
        root_manifest,
        count=1,
    )
    if dependency_count != 1:
        raise ValueError("workspace proctoring-contracts dependency has no version")
    root_manifest_path.write_text(root_manifest, encoding="utf-8")

    tauri_manifest = staging / "desktop/src-tauri/Cargo.toml"
    set_package_manifest_version(tauri_manifest, version)
    set_package_manifest_version(staging / "desktop/native/linux/Cargo.toml", version)
    set_package_manifest_version(staging / "desktop/native/windows/Cargo.toml", version)
    for lock in (
        staging / "desktop/src-tauri/Cargo.lock",
        staging / "desktop/native/linux/Cargo.lock",
        staging / "desktop/native/windows/Cargo.lock",
    ):
        stamp_local_cargo_lock(lock, version)

    config_path = staging / "desktop/src-tauri/tauri.conf.json"
    config = json.loads(config_path.read_text(encoding="utf-8"))
    config["version"] = version
    config_path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")

    package_path = staging / "desktop/package.json"
    package = json.loads(package_path.read_text(encoding="utf-8"))
    package["version"] = version
    package_path.write_text(json.dumps(package, indent=2) + "\n", encoding="utf-8")
    package_lock_path = staging / "desktop/package-lock.json"
    package_lock = json.loads(package_lock_path.read_text(encoding="utf-8"))
    package_lock["version"] = version
    package_lock["packages"][""]["version"] = version
    package_lock_path.write_text(json.dumps(package_lock, indent=2) + "\n", encoding="utf-8")


def copy_tree_path(source: Path, destination: Path) -> None:
    if source.is_dir():
        shutil.copytree(
            source,
            destination,
            ignore=shutil.ignore_patterns(*EXCLUDED_DIRS),
        )
        return
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)


def package_desktop_toolkit(
    version: str,
    source_commit: str,
    output_dir: Path,
    repo_root: Path = ROOT,
) -> Path:
    if not VERSION_RE.fullmatch(version):
        raise ValueError("version must be a semantic version")
    if not COMMIT_RE.fullmatch(source_commit):
        raise ValueError("source commit must be a 40-character lowercase Git SHA")

    output_dir.mkdir(parents=True, exist_ok=True)
    artifact = output_dir / f"proctoring-desktop-toolkit-{version}.tar.gz"
    with tempfile.TemporaryDirectory(prefix="proctoring-desktop-toolkit-") as temporary:
        bundle = Path(temporary) / "proctoring-desktop-toolkit"
        bundle.mkdir()
        workspace = (repo_root / "Cargo.toml").read_text(encoding="utf-8")
        (bundle / "Cargo.toml").write_text(set_workspace_members(workspace), encoding="utf-8")
        for relative in TREE_PATHS:
            copy_tree_path(repo_root / relative, bundle / relative)
        set_desktop_version(bundle, version)

        readme = f"""# Proctoring Desktop Toolkit {version}

This source-only, immutable bundle contains the Tauri application engine,
participant UI, native macOS/Windows/Linux capture backends, and the exact
Rust crates those components use. It preserves the repository-relative paths
used by Cargo, Swift Package Manager, and the Tauri build. Verify this archive
against the release `SHA256SUMS` and verify every extracted file using
`desktop-toolkit.json` before building.

## Build in a branded wrapper

Extract the archive into a dedicated build workspace. Verify the downloaded
archive checksum from the release `SHA256SUMS`, then run
`python3 scripts/verify_desktop_toolkit.py .` from the extracted root. Do not
copy these source files into the host application repository. The host wrapper may provide its
own Tauri config overlay for product name, application identifier, icons, and
window branding, and set the OIDC/API build values from its trusted build
environment. Then run the versioned toolkit build from the `desktop`
directory:

```sh
npm ci
npm run build:tauri -- staging --config /absolute/path/to/host-branding.json
```

Use `stable` to build for the stable update channel. Signed builds require the
matching `PROCTORING_UPDATER_PUBLIC_KEY`, `TAURI_SIGNING_PRIVATE_KEY`, channel
endpoint template, and host OIDC/API values documented in the toolkit desktop
README. Keep those secrets in the host build system. Run on the target OS; this
source bundle is not a cross-platform installer.

The archive version and the Tauri/npm application versions are `{version}`.
The source commit is `{source_commit}`. Third-party and model licensing remain
subject to the source files' notices and the toolkit model provenance policy.
"""
        (bundle / "README.md").write_text(readme, encoding="utf-8")

        payload_files = sorted(path for path in bundle.rglob("*") if path.is_file())
        package_manifest = {
            "schema_version": 1,
            "toolkit_version": version,
            "source_commit": source_commit,
            "license": "Apache-2.0 for first-party code; third-party notices are included with sources",
            "desktop": {
                "tauri_package": "proctoring-desktop",
                "tauri_version": version,
                "frontend_package": "@beloai/proctoring-desktop",
                "frontend_version": version,
                "targets": ["macos-intel", "macos-apple-silicon", "windows-x64", "linux-x64"],
                "artifact_kind": "source-only",
            },
            "analysis_assets": {
                "status": "not-bundled",
                "runtime_files": [],
                "model_files": [],
                "capability": (
                    "This source bundle contains no local analysis runtime libraries or model weights. "
                    "Model-backed analysis must report unavailable until approved local assets are "
                    "provisioned and declared in a future bundle."
                ),
            },
            "included_crates": [
                {"name": name, "version": version, "path": path}
                for name, path in [
                    ("proctoring-contracts", "crates/contracts"),
                    ("proctoring-client-core", "crates/client-core"),
                    ("proctoring-analysis-runtime", "crates/analysis-runtime"),
                    ("proctoring-desktop", "desktop/src-tauri"),
                    ("proctoring-linux-capture", "desktop/native/linux"),
                    ("proctoring-windows-capture", "desktop/native/windows"),
                ]
            ],
            "files": [
                {"path": path.relative_to(bundle).as_posix(), "sha256": sha256(path.read_bytes())}
                for path in payload_files
            ],
            "manifest_integrity": "The manifest itself is excluded from its file list; verify the archive checksum from release SHA256SUMS first.",
        }
        (bundle / "desktop-toolkit.json").write_text(
            json.dumps(package_manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

        all_files = sorted(path for path in bundle.rglob("*") if path.is_file())
        with artifact.open("wb") as raw:
            with gzip.GzipFile(fileobj=raw, mode="wb", mtime=0, filename="") as zipped:
                with tarfile.open(fileobj=zipped, mode="w") as tar:
                    for path in all_files:
                        archive_path = path.relative_to(bundle.parent).as_posix()
                        tar.addfile(normalized_tar_info(path, archive_path), io.BytesIO(path.read_bytes()))
    return artifact


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="semantic toolkit release version")
    parser.add_argument("source_commit", help="40-character lowercase Git SHA")
    parser.add_argument("output_dir", type=Path, help="output directory for the bundle")
    args = parser.parse_args()
    verify_source_checkout(ROOT, args.source_commit, SOURCE_PATHS, EXCLUDED_DIRS)
    artifact = package_desktop_toolkit(args.version, args.source_commit, args.output_dir)
    print(f"{artifact}  {sha256(artifact.read_bytes())}")


if __name__ == "__main__":
    main()
