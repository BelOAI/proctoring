"""Compare the two application graphs and vendored source against published archives."""
import difflib
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tomllib


ROOT = Path(__file__).resolve().parents[2]
VENDOR = ROOT / "desktop/native/vendor/realtime"
CHANGED = {
    "livekit": {
        "Cargo.toml", "src/lib.rs", "src/plugin.rs", "src/room/mod.rs",
        "src/room/participant/local_participant.rs", "src/room/publication/mod.rs",
        "src/room/publication/remote.rs", "src/room/track/remote_audio_track.rs",
        "src/rtc_engine/lk_runtime.rs", "src/rtc_engine/mod.rs", "src/rtc_engine/rtc_session.rs",
        "src/utils/debouncer.rs", "src/utils/promise.rs", "src/utils/ttl_map.rs",
        "src/utils/tx_queue.rs",
    },
    "livekit-data-stream": {
        "Cargo.toml", "src/lib.rs", "src/info.rs", "src/outgoing/manager.rs",
    },
    "pbjson-types": {"Cargo.toml", "src/timestamp.rs"},
}


def check_graph(app, pins):
    manifest = tomllib.loads((app / "Cargo.toml").read_text())
    packages = tomllib.loads((app / "Cargo.lock").read_text())["package"]
    if any(pkg["name"] == "chrono" for pkg in packages):
        raise ValueError(f"{app.name} still resolves chrono")
    for name, pin in pins.items():
        patch = manifest["patch"]["crates-io"][name]
        if (app / patch["path"]).resolve() != VENDOR / name:
            raise ValueError(f"unexpected {name} patch path in {app.name}")
        matches = [pkg for pkg in packages if pkg["name"] == name]
        if len(matches) != 1 or matches[0]["version"] != pin["version"] or "source" in matches[0]:
            raise ValueError(f"{app.name} must resolve only the local {name} package")
    print(f"{app.name} uses the expected three patches without chrono")


def source_delta(name, pin):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", pin["version"]):
        raise ValueError(f"invalid version for {name}")
    prefix = f'{name}-{pin["version"]}'
    raw = subprocess.check_output([
        "curl", "--fail", "--silent", "--show-error", "--retry", "3", "--max-time", "45",
        f"https://static.crates.io/crates/{name}/{prefix}.crate",
    ])
    if hashlib.sha256(raw).hexdigest() != pin["checksum"]:
        raise ValueError(f"registry checksum mismatch for {name}")

    # Compare in memory. No downloaded files are executed or extracted.
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as archive:
        revision = json.load(archive.extractfile(f"{prefix}/.cargo_vcs_info.json"))
        if revision["git"]["sha1"] != pin["revision"]:
            raise ValueError(f"upstream revision mismatch for {name}")
        published = {}
        for entry in archive.getmembers():
            relative = entry.name.removeprefix(prefix + "/")
            if entry.isfile() and (relative.startswith("src/") or relative in {
                "Cargo.toml", "README.md", "build.rs", "descriptors.bin",
            }):
                published[relative] = archive.extractfile(entry).read()

    local = VENDOR / name
    files = {p.relative_to(local).as_posix(): p.read_bytes() for p in local.rglob("*") if p.is_file()}
    added = {"src/legacy.rs"} if name == "livekit" else set()
    if files.keys() != published.keys() | added or published.keys() & added:
        raise ValueError(f"{name} library file set changed: {files.keys() ^ published.keys()}")
    changed = {p for p in published if files[p] != published[p]}
    if changed != CHANGED[name]:
        raise ValueError(f"unexpected {name} edits: {changed ^ CHANGED[name]}")
    manifest = tomllib.loads(files["Cargo.toml"].decode())
    package = manifest["package"]
    if (package["name"], package["version"], package["repository"], package["publish"]) != (
        name, pin["version"], pin["repository"], False,
    ):
        raise ValueError(f"invalid package metadata for {name}")
    original = tomllib.loads(published["Cargo.toml"].decode())
    expected = original["dependencies"]
    del expected["chrono"]
    if name != "livekit":
        features = ["parsing"] if name == "pbjson-types" else ["large-dates"]
        expected["time"] = {"version": "0.3.55", "features": features}
    for key in ("dependencies", "features", "build-dependencies", "target"):
        if manifest.get(key) != original.get(key):
            raise ValueError(f"unexpected {key} in {name}")
    for path in sorted(changed | added):
        yield from difflib.unified_diff(
            published.get(path, b"").decode().splitlines(keepends=True),
            files[path].decode().splitlines(keepends=True),
            fromfile="/dev/null" if path in added else f"a/{name}/{path}", tofile=f"b/{name}/{path}",
        )
    print(f"Verified {prefix} against {pin['revision']}")


def main(delta):
    pins = json.loads((VENDOR / "upstream.json").read_text())
    if pins.keys() != CHANGED.keys():
        raise ValueError("unexpected upstream crate set")
    for app in (ROOT / "desktop/src-tauri", ROOT / "tools/live-view-qualifier"):
        check_graph(app, pins)
    with delta.open("w") as output:
        for name, pin in pins.items():
            output.writelines(source_delta(name, pin))


if __name__ == "__main__":
    main(Path(sys.argv[1]))
