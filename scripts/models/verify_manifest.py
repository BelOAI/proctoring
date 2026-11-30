#!/usr/bin/env python3
"""Validate the model inventory and enforce a strict publication gate.

Model bytes are intentionally absent from this repository. Optional inputs are
looked up beneath ``<artifact-root>/<model-id>/<artifact-name>`` and verified
against the metadata-only pins in docs/model-manifest.json.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path
from typing import Any

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
REQUIRED_PROVENANCE = ("source_revision", "export_recipe", "evidence")


class ManifestError(ValueError):
    pass


def load_manifest(path: Path) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ManifestError(f"cannot read model manifest: {error}") from error
    if not isinstance(value, dict):
        raise ManifestError("model manifest root must be an object")
    validate_manifest(value)
    return value


def validate_manifest(value: dict[str, Any]) -> None:
    if value.get("schema_version") != 1:
        raise ManifestError("schema_version must be 1")
    if not isinstance(value.get("manifest_version"), str) or not value["manifest_version"].strip():
        raise ManifestError("manifest_version is required")
    bundle = value.get("bundle")
    if not isinstance(bundle, dict) or bundle.get("status") not in {"not-published", "approved"}:
        raise ManifestError("bundle.status must be not-published or approved")
    models = value.get("models")
    if not isinstance(models, list) or not models:
        raise ManifestError("models must be a non-empty array")
    ids: set[str] = set()
    for index, model in enumerate(models):
        prefix = f"models[{index}]"
        if not isinstance(model, dict):
            raise ManifestError(f"{prefix} must be an object")
        model_id = model.get("id")
        if not isinstance(model_id, str) or not model_id or model_id in ids:
            raise ManifestError(f"{prefix}.id must be non-empty and unique")
        ids.add(model_id)
        if not isinstance(model.get("version"), str) or not model["version"].strip():
            raise ManifestError(f"{prefix}.version is required")
        source = model.get("source")
        if not isinstance(source, dict) or not all(
            isinstance(source.get(field), str) and source[field].strip()
            for field in ("kind", "reference")
        ):
            raise ManifestError(f"{prefix}.source needs kind and reference")
        provenance = model.get("provenance")
        if not isinstance(provenance, dict) or not all(
            isinstance(provenance.get(field), str) and provenance[field].strip()
            for field in REQUIRED_PROVENANCE
        ):
            raise ManifestError(
                f"{prefix}.provenance must provide non-empty source_revision, export_recipe, and evidence"
            )
        license_info = model.get("license")
        if not isinstance(license_info, dict) or license_info.get("review_status") not in {
            "not-reviewed", "approved"
        }:
            raise ManifestError(f"{prefix}.license.review_status must be explicit")
        redistribution = model.get("redistribution")
        if not isinstance(redistribution, dict) or redistribution.get("status") not in {
            "not-reviewed", "approved"
        } or not isinstance(redistribution.get("bundled"), bool):
            raise ManifestError(f"{prefix}.redistribution status and bundled flag are required")
        compatibility = model.get("compatibility")
        if not isinstance(compatibility, dict) or not isinstance(compatibility.get("intended_targets"), list) or not isinstance(compatibility.get("validated_targets"), list):
            raise ManifestError(f"{prefix}.compatibility must declare intended and validated targets")
        artifacts = model.get("artifacts")
        if not isinstance(artifacts, list) or not artifacts:
            raise ManifestError(f"{prefix}.artifacts must be a non-empty array")
        names: set[str] = set()
        for artifact_index, artifact in enumerate(artifacts):
            artifact_prefix = f"{prefix}.artifacts[{artifact_index}]"
            if not isinstance(artifact, dict):
                raise ManifestError(f"{artifact_prefix} must be an object")
            name = artifact.get("name")
            if not isinstance(name, str) or not name or name in names:
                raise ManifestError(f"{artifact_prefix}.name must be non-empty and unique")
            names.add(name)
            if not isinstance(artifact.get("role"), str) or not artifact["role"].strip():
                raise ManifestError(f"{artifact_prefix}.role is required")
            if not isinstance(artifact.get("legacy_path"), str) or not artifact["legacy_path"].strip():
                raise ManifestError(f"{artifact_prefix}.legacy_path provenance is required")
            if not isinstance(artifact.get("sha256"), str) or not SHA256_RE.fullmatch(artifact["sha256"]):
                raise ManifestError(f"{artifact_prefix}.sha256 must be lowercase hexadecimal SHA-256")


def verify_artifacts(manifest: dict[str, Any], root: Path) -> int:
    checked = 0
    root = root.resolve(strict=True)
    for model in manifest["models"]:
        for artifact in model["artifacts"]:
            relative = Path(model["id"]) / artifact["name"]
            if relative.is_absolute() or ".." in relative.parts:
                raise ManifestError(f"unsafe artifact path: {relative}")
            candidate = root / relative
            if candidate.is_symlink():
                raise ManifestError(f"artifact symlinks are not allowed: {relative}")
            try:
                resolved = candidate.resolve(strict=True)
            except OSError as error:
                raise ManifestError(f"missing artifact {relative}: {error}") from error
            if not resolved.is_relative_to(root) or not resolved.is_file():
                raise ManifestError(f"artifact path escapes input root or is not a file: {relative}")
            digest_builder = hashlib.sha256()
            with resolved.open("rb") as artifact_file:
                for chunk in iter(lambda: artifact_file.read(1024 * 1024), b""):
                    digest_builder.update(chunk)
            digest = digest_builder.hexdigest()
            if digest != artifact["sha256"]:
                raise ManifestError(f"SHA-256 mismatch for {relative}: expected {artifact['sha256']}, got {digest}")
            checked += 1
    return checked


def validate_release_gate(manifest: dict[str, Any]) -> None:
    if manifest.get("status") != "approved" or manifest["bundle"].get("status") != "approved":
        raise ManifestError("model bundle is not approved for release")
    for model in manifest["models"]:
        model_id = model["id"]
        if model["redistribution"]["status"] != "approved" or model["license"]["review_status"] != "approved":
            raise ManifestError(f"{model_id} has no approved redistribution/license review")
        if not model["redistribution"]["bundled"]:
            raise ManifestError(f"{model_id} is not marked for bundling")
        if not isinstance(model["license"].get("identifier"), str) or not model["license"]["identifier"].strip():
            raise ManifestError(f"{model_id} has no reviewed license identifier")
        source_revision = model["provenance"].get("source_revision")
        if (
            not isinstance(source_revision, str)
            or not source_revision.strip()
            or source_revision.lower().startswith(("not-established", "unknown", "unavailable"))
        ):
            raise ManifestError(f"{model_id} has incomplete source revision provenance")
        recipe = model["provenance"]["export_recipe"].lower()
        if "not-reproduced" in recipe or "not yet reproduced" in recipe:
            raise ManifestError(f"{model_id} has no reproduced build/export recipe")
        compatibility = model["compatibility"]
        if not compatibility["intended_targets"] or not set(compatibility["intended_targets"]).issubset(set(compatibility["validated_targets"])):
            raise ManifestError(f"{model_id} is missing target compatibility qualification")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, nargs="?", default=Path("docs/model-manifest.json"))
    parser.add_argument("--artifact-root", type=Path, help="verify external bytes under <root>/<model-id>/<artifact-name>")
    parser.add_argument("--release-gate", action="store_true", help="require approved licenses, provenance, and target qualification")
    args = parser.parse_args(argv)
    try:
        manifest = load_manifest(args.manifest)
        if args.release_gate:
            if args.artifact_root is None:
                raise ManifestError("--release-gate requires --artifact-root")
            validate_release_gate(manifest)
        checked = verify_artifacts(manifest, args.artifact_root) if args.artifact_root else 0
    except ManifestError as error:
        print(f"model manifest: {error}", file=sys.stderr)
        return 1
    print(f"model manifest valid: {len(manifest['models'])} model entries, {checked} artifacts verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
