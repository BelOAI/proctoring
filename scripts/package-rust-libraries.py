#!/usr/bin/env python3
"""Build a deterministic source bundle of reusable Rust toolkit libraries."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import re
import shutil
import tarfile
import tempfile
import tomllib
from pathlib import Path
from release_source import verify_source_checkout


REPO_ROOT = Path(__file__).resolve().parents[1]
LIBRARIES = (
    ("proctoring-contracts", "crates/contracts"),
    ("proctoring-client-core", "crates/client-core"),
    ("proctoring-entitlements", "crates/entitlements"),
    ("proctoring-analysis-runtime", "crates/analysis-runtime"),
)
VERSION_RE = re.compile(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?\Z")
COMMIT_RE = re.compile(r"[0-9a-f]{40}\Z")
SOURCE_PATHS = (
    "Cargo.toml",
    "LICENSE",
    *(path for _, path in LIBRARIES),
    "scripts/package-rust-libraries.py",
    "scripts/release_source.py",
)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def set_bundle_members(manifest: str) -> str:
    member_list = json.dumps([path for _, path in LIBRARIES])
    updated, count = re.subn(
        r"(?m)^members\s*=\s*\[[^\n]*\]$",
        f"members = {member_list}",
        manifest,
        count=1,
    )
    if count != 1:
        raise ValueError("workspace manifest must contain a single-line members list")
    return updated


def set_release_versions(manifest: str, version: str) -> str:
    lines = manifest.splitlines()
    section = ""
    for index, line in enumerate(lines):
        if line.startswith("["):
            section = line
        if section == "[workspace.package]" and re.match(r"^version\s*=", line):
            lines[index] = f'version = "{version}"'
        elif section == "[workspace.dependencies]" and re.match(
            r"^proctoring-(?:contracts|analysis-runtime)\s*=", line
        ):
            lines[index] = re.sub(r'version\s*=\s*"[^"]+"', f'version = "{version}"', line)
    return "\n".join(lines) + "\n"


def workspace_dependency_names(repo_root: Path) -> set[str]:
    def collect(value: object) -> set[str]:
        if not isinstance(value, dict):
            return set()
        names: set[str] = set()
        for key, nested in value.items():
            if isinstance(nested, dict) and nested.get("workspace") is True:
                names.add(key)
            else:
                names.update(collect(nested))
        return names

    names: set[str] = set()
    for _, relative_path in LIBRARIES:
        manifest = tomllib.loads(
            (repo_root / relative_path / "Cargo.toml").read_text(encoding="utf-8")
        )
        names.update(collect(manifest))
    return names


def prune_unused_workspace_dependencies(manifest: str, needed: set[str]) -> str:
    lines = manifest.splitlines()
    result: list[str] = []
    in_dependencies = False
    for line in lines:
        if line.startswith("["):
            in_dependencies = line == "[workspace.dependencies]"
            result.append(line)
            continue
        if in_dependencies:
            match = re.match(r"^([A-Za-z0-9_-]+)\s*=", line)
            if match and match.group(1) not in needed:
                continue
        result.append(line)
    return "\n".join(result) + "\n"


def verify_source_versions(repo_root: Path) -> None:
    root_manifest = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    workspace_version = root_manifest["workspace"]["package"]["version"]
    if not VERSION_RE.fullmatch(workspace_version):
        raise ValueError("workspace package version is not a semantic version")
    for package, relative_path in LIBRARIES:
        manifest_path = repo_root / relative_path / "Cargo.toml"
        manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        package_version = manifest["package"].get("version")
        if package_version not in (workspace_version, {"workspace": True}):
            raise ValueError(f"{package} declares unexpected version {package_version!r}")
        if package_version == {"workspace": True} and workspace_version == "":
            raise ValueError(f"{package} inherits an empty workspace version")


def add_file(tar: tarfile.TarFile, source: Path, archive_name: str) -> None:
    data = source.read_bytes()
    info = tarfile.TarInfo(archive_name)
    info.size = len(data)
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.mode = 0o755 if source.suffix == ".sh" else 0o644
    import io

    tar.addfile(info, io.BytesIO(data))


def package_rust_libraries(
    version: str,
    source_commit: str,
    output_dir: Path,
    repo_root: Path = REPO_ROOT,
) -> Path:
    if not VERSION_RE.fullmatch(version):
        raise ValueError("version must be a semantic version")
    if not COMMIT_RE.fullmatch(source_commit):
        raise ValueError("source commit must be a 40-character lowercase Git SHA")
    verify_source_versions(repo_root)

    output_dir.mkdir(parents=True, exist_ok=True)
    artifact = output_dir / f"proctoring-rust-libraries-{version}.tar.gz"
    with tempfile.TemporaryDirectory(prefix="proctoring-rust-libraries-") as temporary:
        staging = Path(temporary) / "proctoring-rust-libraries"
        staging.mkdir()
        root_manifest = (repo_root / "Cargo.toml").read_text(encoding="utf-8")
        root_manifest = set_bundle_members(root_manifest)
        root_manifest = set_release_versions(root_manifest, version)
        root_manifest = prune_unused_workspace_dependencies(
            root_manifest, workspace_dependency_names(repo_root)
        )
        (staging / "Cargo.toml").write_text(root_manifest, encoding="utf-8")
        shutil.copyfile(repo_root / "LICENSE", staging / "LICENSE")
        for _, relative_path in LIBRARIES:
            source = repo_root / relative_path
            destination = staging / relative_path
            shutil.copytree(
                source,
                destination,
                ignore=shutil.ignore_patterns("target", ".git", "__pycache__"),
            )

        readme = f"""# Proctoring Rust libraries {version}

This immutable source bundle contains the reusable `proctoring-contracts`,
`proctoring-client-core`, `proctoring-entitlements`, and
`proctoring-analysis-runtime` crates. Verify the artifact against the
release's `SHA256SUMS` before extracting it into the branded client's build
workspace. The bundle manifest records the source commit and a SHA-256 for
every included source file.

Use the extracted crate directories as exact-version path dependencies from
the wrapper's build workspace, for example:

```toml
proctoring-client-core = {{ version = "={version}", path = "../proctoring-rust-libraries/crates/client-core" }}
proctoring-contracts = {{ version = "={version}", path = "../proctoring-rust-libraries/crates/contracts" }}
```

The wrapper should keep its own `Cargo.lock` to pin third-party dependencies.
The bundle does not include a registry cache or server crates.

This is the reusable Rust API/core package. Tauri commands and the
platform-specific capture backends are not yet separately consumable Rust
libraries; a branded desktop build still needs the matching versioned desktop
and native-source artifact plus the frontend wrapper.
"""
        (staging / "README.md").write_text(readme, encoding="utf-8")

        files = sorted(path for path in staging.rglob("*") if path.is_file())
        package_manifest = {
            "schema_version": 1,
            "toolkit_version": version,
            "source_commit": source_commit,
            "rust_version": tomllib.loads(root_manifest)["workspace"]["package"]["rust-version"],
            "license": "Apache-2.0",
            "packages": [
                {"name": name, "version": version, "path": relative_path}
                for name, relative_path in LIBRARIES
            ],
            "files": [
                {
                    "path": path.relative_to(staging).as_posix(),
                    "sha256": sha256_file(path),
                }
                for path in files
            ],
        }
        manifest_path = staging / "rust-libraries.json"
        manifest_path.write_text(
            json.dumps(package_manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
        files = sorted(path for path in staging.rglob("*") if path.is_file())
        with artifact.open("wb") as raw:
            with gzip.GzipFile(fileobj=raw, mode="wb", mtime=0, filename="") as zipped:
                with tarfile.open(fileobj=zipped, mode="w") as tar:
                    for path in files:
                        add_file(tar, path, path.relative_to(staging.parent).as_posix())
    return artifact


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="semantic toolkit release version")
    parser.add_argument("source_commit", help="40-character lowercase Git commit SHA")
    parser.add_argument("output_dir", type=Path, help="directory for the .tar.gz artifact")
    args = parser.parse_args()
    verify_source_checkout(
        REPO_ROOT,
        args.source_commit,
        SOURCE_PATHS,
        ("target", "__pycache__"),
    )
    artifact = package_rust_libraries(args.version, args.source_commit, args.output_dir)
    print(f"{artifact}  {sha256_file(artifact)}")


if __name__ == "__main__":
    main()
