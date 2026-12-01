#!/usr/bin/env python3
"""Verify an extracted Proctoring Desktop Toolkit bundle."""

from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path, PurePosixPath


IGNORED_BUILD_DIRS = {".build", "dist", "node_modules", "target", "__pycache__"}
RUNTIME_SUFFIXES = {".dll", ".dylib", ".wasm"}
MODEL_SUFFIXES = {".bin", ".ggml", ".gguf", ".onnx", ".task", ".tflite", ".traineddata"}
MACH_O_MAGICS = {
    b"\xfe\xed\xfa\xce", b"\xce\xfa\xed\xfe", b"\xfe\xed\xfa\xcf",
    b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca",
    b"\xca\xfe\xba\xbf", b"\xbf\xba\xfe\xca",
}


def _asset_records(value: object, expected_kind: str, root: str) -> tuple[list[str], list[str]]:
    """Validate typed artifact records and return their paths and errors."""
    if not isinstance(value, list):
        return [], [f"analysis_assets {root}_files must be an array"]

    paths: list[str] = []
    errors: list[str] = []
    for index, item in enumerate(value):
        if not isinstance(item, dict) or set(item) != {"path", "kind"}:
            errors.append(f"analysis_assets {root}_files[{index}] must contain path and kind")
            continue
        relative = item["path"]
        if not isinstance(relative, str) or not relative:
            errors.append(f"analysis_assets {root}_files[{index}].path must be non-empty")
            continue
        path = PurePosixPath(relative)
        if path.is_absolute() or ".." in path.parts:
            errors.append(f"analysis_assets contains an unsafe path: {relative}")
            continue
        directory = "runtime" if root == "runtime" else "models"
        if len(path.parts) < 3 or path.parts[:2] != ("analysis-assets", directory):
            errors.append(f"analysis asset must be under analysis-assets/{directory}/: {relative}")
            continue
        if item["kind"] != expected_kind:
            errors.append(f"analysis asset has the wrong kind: {relative}")
            continue
        suffix = path.suffix.lower()
        if expected_kind == "runtime-binary":
            valid_suffix = suffix in RUNTIME_SUFFIXES or bool(re.search(r"\.so(?:\.\d+)*$", path.name))
        else:
            valid_suffix = suffix in MODEL_SUFFIXES
        if not valid_suffix:
            errors.append(f"analysis asset has an unsupported {expected_kind} file type: {relative}")
            continue
        paths.append(relative)
    return paths, errors


def verify_analysis_assets(manifest: dict, declared_files: set[str], bundle: Path) -> list[str]:
    """Reject missing or overstated local-analysis asset declarations."""
    analysis = manifest.get("analysis_assets")
    if not isinstance(analysis, dict):
        return ["desktop toolkit manifest must declare analysis_assets"]

    status = analysis.get("status")
    capability = analysis.get("capability")
    if status not in {"not-bundled", "bundled"}:
        return ["analysis_assets.status must be not-bundled or bundled"]
    if not isinstance(capability, str) or not capability.strip():
        return ["analysis_assets.capability must state the supported capability"]

    runtime_files, runtime_errors = _asset_records(analysis.get("runtime_files"), "runtime-binary", "runtime")
    model_files, model_errors = _asset_records(analysis.get("model_files"), "model", "models")
    if runtime_errors or model_errors:
        return runtime_errors + model_errors
    assets = runtime_files + model_files
    if len(assets) != len(set(assets)):
        return ["analysis_assets contains duplicate runtime or model paths"]
    for relative in assets:
        if relative not in declared_files:
            return [f"analysis asset is not included in the file manifest: {relative}"]
    for relative in runtime_files:
        path = bundle.joinpath(*PurePosixPath(relative).parts)
        if not path.is_file() or path.is_symlink():
            continue  # The general file inventory reports missing files and symlinks.
        prefix = path.read_bytes()[:4]
        suffix = path.suffix.lower()
        if suffix == ".dll":
            recognized = prefix.startswith(b"MZ")
        elif suffix == ".dylib":
            recognized = prefix in MACH_O_MAGICS
        elif suffix == ".wasm":
            recognized = prefix == b"\x00asm"
        else:
            recognized = bool(re.search(r"\.so(?:\.\d+)*$", path.name)) and prefix == b"\x7fELF"
        if not recognized:
            return [f"analysis runtime is not a recognized native binary: {relative}"]

    if status == "bundled" and (not runtime_files or not model_files):
        return ["analysis_assets claims bundled capability without declared runtime and model files"]
    if status == "not-bundled" and assets:
        return ["analysis_assets lists files while status is not-bundled"]
    if status == "not-bundled" and "unavailable" not in capability.lower():
        return ["not-bundled analysis_assets must state that model-backed analysis is unavailable"]
    return []


def verify(bundle: Path) -> list[str]:
    errors: list[str] = []
    manifest_path = bundle / "desktop-toolkit.json"
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        return [f"cannot read desktop-toolkit.json: {error}"]
    if manifest.get("schema_version") != 1 or not isinstance(manifest.get("files"), list):
        return ["unsupported desktop toolkit manifest schema"]

    declared: set[str] = set()
    for item in manifest["files"]:
        relative = item.get("path") if isinstance(item, dict) else None
        digest = item.get("sha256") if isinstance(item, dict) else None
        if not isinstance(relative, str) or not isinstance(digest, str):
            errors.append("manifest contains an invalid file record")
            continue
        path_part = PurePosixPath(relative)
        if path_part.is_absolute() or ".." in path_part.parts or relative in declared:
            errors.append(f"manifest contains an unsafe or duplicate path: {relative}")
            continue
        declared.add(relative)
        file_path = bundle.joinpath(*path_part.parts)
        if file_path.is_symlink() or not file_path.is_file():
            errors.append(f"manifest file is missing or is a symlink: {relative}")
            continue
        try:
            resolved = file_path.resolve(strict=True)
            resolved.relative_to(bundle.resolve())
        except (OSError, ValueError):
            errors.append(f"manifest file escapes the bundle root: {relative}")
            continue
        digest_actual = hashlib.sha256(file_path.read_bytes()).hexdigest()
        if digest_actual != digest:
            errors.append(f"SHA-256 mismatch: {relative}")

    errors.extend(verify_analysis_assets(manifest, declared, bundle))

    actual: set[str] = set()
    for path in bundle.rglob("*"):
        if not path.is_file():
            continue
        relative_parts = path.relative_to(bundle).parts
        if any(part in IGNORED_BUILD_DIRS for part in relative_parts):
            continue
        relative = path.relative_to(bundle).as_posix()
        if relative != "desktop-toolkit.json":
            actual.add(relative)
    undeclared = actual - declared
    missing = declared - actual
    if undeclared:
        errors.append("unlisted source files: " + ", ".join(sorted(undeclared)[:10]))
    if missing:
        errors.append("missing manifest files: " + ", ".join(sorted(missing)[:10]))
    return errors


def main() -> int:
    bundle = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent
    errors = verify(bundle)
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
        return 1
    manifest = json.loads((bundle / "desktop-toolkit.json").read_text(encoding="utf-8"))
    print(f"verified desktop toolkit {manifest['toolkit_version']} ({manifest['source_commit']})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
