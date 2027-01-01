#!/usr/bin/env python3
"""Provision one universal executable and rebundle it without a compiler."""
import argparse
import gzip
import hashlib
import json
import os
import platform
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from urllib.parse import urlsplit
from zipfile import ZipFile, ZIP_DEFLATED

ROOT = Path(__file__).resolve().parents[1]
DESKTOP = ROOT / "desktop"
NATIVE = DESKTOP / "src-tauri"
EXAMPLES = NATIVE / "installation"
VERSION = json.loads((NATIVE / "tauri.conf.json").read_text())["version"]
TARGETS = {"linux-deb-ubuntu-22.04": "deb", "linux-deb-ubuntu-24.04": "deb",
           "linux-rpm": "rpm", "linux-appimage": "appimage", "windows-nsis-x64": "nsis",
           "macos-dmg-x64": "dmg", "macos-dmg-arm64": "dmg"}
TAG = b"PROCTORING-INSTALLATION-V1:"
SIZE = 8192
BLANK = TAG.ljust(SIZE, b"\0")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def unique(pairs):
    if len(dict(pairs)) != len(pairs):
        raise ValueError("duplicate property")
    return dict(pairs)


def configuration(path):
    data = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique)
    schema = json.loads((EXAMPLES / "installation.schema.json").read_text())
    if type(data) is not dict or set(data)-schema["properties"].keys() or set(schema["required"])-data.keys():
        raise ValueError("unexpected or missing configuration keys")
    for key, value in data.items():
        if key == "schema_version":
            if type(value) is not int or value != 1:
                raise ValueError(key)
        elif key == "managed_linux":
            if type(value) is not bool:
                raise ValueError(key)
        else:
            rule = schema["properties"][key]
            base = schema["$defs"][rule["$ref"].split("/")[-1]] if "$ref" in rule else rule
            if type(value) is not str or len(value) > base.get("maxLength", 8192) or not re.fullmatch(base["pattern"],value):
                raise ValueError(key)
            if key in ("api_base","issuer"):
                url = urlsplit(value)
                if (url.port in (0,443) or (url.port and not url.netloc.endswith(":"+str(url.port)))
                    or any(p in (".","..") for p in url.path.split("/"))
                    or any(not re.fullmatch("[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?",part) for part in url.hostname.split("."))
                    or url.hostname.split(".")[-1].isdigit()
                    or (key=="api_base" and not value.endswith("/v1"))):
                    raise ValueError(key)
    payload = json.dumps(data, ensure_ascii=False, sort_keys=True, separators=(",",":")).encode()
    if len(payload)+len(TAG)+32 >= SIZE:
        raise ValueError("configuration too large")
    return payload


def provision(original, payload):
    if original.count(BLANK)!=1:
        raise ValueError("expected exactly one unused configuration slot")
    slot = (TAG+hashlib.sha256(payload).digest()+payload).ljust(SIZE,b"\0")
    return original.replace(BLANK,slot,1)


def checked(source, name):
    entries = [line[:64] for line in (source/"SHA256SUMS").read_text().splitlines()
               if line[64:] in ("  ./"+name,"  "+name)]
    data = (source/name).read_bytes()
    if entries != [digest(data)]:
        raise ValueError("missing, duplicate or invalid checksum for "+name)
    return data


def prepare(exe, data, payload):
    exe.parent.mkdir(parents=True, exist_ok=True)
    exe.write_bytes(provision(data,payload))
    exe.chmod(0o755)
    if sys.platform == "darwin":
        subprocess.run(["codesign","--force","--sign","-",exe], check=True)


def probe(exe, payload):
    subprocess.run([exe, "--check-installation="+digest(payload)],check=True,timeout=30)


def filename(target):
    return f"repack-{target}-{VERSION}.bin.gz"


def source_commit():
    toolkit = ROOT / "desktop-toolkit.json"
    if toolkit.exists():
        metadata = json.loads(toolkit.read_bytes(), object_pairs_hook=unique)
        if metadata["toolkit_version"] != VERSION:
            raise ValueError("toolkit and desktop versions differ")
        sha = metadata["source_commit"]
    else:
        sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if not isinstance(sha, str) or not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("invalid source commit")
    return sha


def verified_input(target, source, sha):
    name = filename(target)
    report = json.loads(checked(source, f"repack-{target}.json"), object_pairs_hook=unique)
    if report["version"] != VERSION or report["file"] != name or report["source_sha"] != sha:
        raise ValueError("universal executable does not match the toolkit revision and target")
    compressed = checked(source, name)
    if digest(compressed) != report["sha256"]:
        raise ValueError("archive differs from the build report")
    base = gzip.decompress(compressed)
    if digest(base) != report["base_executable"]:
        raise ValueError("executable differs from the build report")
    return base, report


def write_sums(out):
    lines = [f"{digest(p.read_bytes())}  {p.name}\n" for p in sorted(out.iterdir())
             if p.name != "SHA256SUMS" and p.is_file()]
    (out/"SHA256SUMS").write_text("".join(lines), encoding="utf-8")


def stage(target, out):
    windows = TARGETS[target]=="nsis"
    root = NATIVE/"target"
    if windows:
        root /= "x86_64-pc-windows-msvc"
    binary = "proctoring-desktop"+(".exe" if windows else "")
    data = (root/"release"/binary).read_bytes()
    out.mkdir(parents=True,exist_ok=True)
    archive = out/filename(target)
    archive.write_bytes(gzip.compress(data, compresslevel=5,mtime=0))
    sha = source_commit()
    variants = []
    with tempfile.TemporaryDirectory() as scratch:
        for label in ("alpha","beta"):
            payload = configuration(EXAMPLES/(label+".json"))
            exe = Path(scratch)/label/binary
            prepare(exe,data,payload)
            if not windows or sys.platform=="win32":
                probe(exe,payload)
            variants.append({"configuration":digest(payload),"executable":digest(exe.read_bytes())})
    if variants[0]["executable"] == variants[1]["executable"]:
        raise ValueError("the two profiles produced identical executables")
    (out/f"repack-{target}.json").write_text(json.dumps({
        "version":VERSION,"source_sha":sha,"file":archive.name,
        "sha256":digest(archive.read_bytes()),"base_executable":digest(data),
        "native_probe":not windows or sys.platform=="win32","variants":variants},indent=2)+"\n")
    write_sums(out)
    verified_input(target, out, sha)


def package(target, source, config, out):
    payload = configuration(config)
    sha = source_commit()
    data, report = verified_input(target, source, sha)
    host = {"darwin": "macos", "win32": "windows", "linux": "linux"}.get(sys.platform)
    if target.split("-")[0] != host:
        raise ValueError("package on the target operating system")
    if host == "macos" and platform.machine() != ("arm64" if target.endswith("arm64") else "x86_64"):
        raise ValueError("package on the target macOS architecture")
    if out.exists() or out.is_symlink():
        raise FileExistsError(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    # Publish the output directory only after both the bundle and its checksums exist.
    for attempt in range(1, 4):
        try:
            with tempfile.TemporaryDirectory(dir=out.parent) as scratch:
                staged = Path(scratch)/"output"
                bundle(target, data, payload, staged, report)
                staged.rename(out)
            return
        except subprocess.CalledProcessError as error:
            if (attempt == 3 or TARGETS[target] != "dmg"
                    or not isinstance(error.output, bytes)
                    or b"hdiutil: create failed - Resource busy" not in error.output):
                raise
            print(f"Temporary disk image busy on attempt {attempt}. Retrying in a fresh directory.",
                  file=sys.stderr)
            time.sleep(5)


def bundle(target, data, payload, out, report):
    fmt = TARGETS[target]
    windows = fmt=="nsis"
    out.mkdir(parents=True,exist_ok=False)
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp).resolve()
        binary = "proctoring-desktop"+(".exe" if windows else "")
        exe = root/"release"/binary
        prepare(exe,data,payload)
        probe(exe,payload)
        configured = digest(exe.read_bytes())
        if windows:
            with ZipFile(out/f"beloai-proctoring-{VERSION}-windows-x64.zip","w",ZIP_DEFLATED) as z:
                z.write(exe,binary)
                z.writestr("resources/portable",b"1\n")
        if fmt=="appimage":
            subprocess.run(["bash","scripts/prepare-appimage-runtime.sh"],cwd=DESKTOP,check=True)
        cli = DESKTOP/"node_modules/@tauri-apps/cli/tauri.js"
        env = dict(os.environ,CARGO_TARGET_DIR=str(root),CI="true")
        bundled = subprocess.run(["node",cli,"bundle","--ci","--no-sign","--no-binary-patching",
                        "--bundles",fmt,"--config","src-tauri/tauri.release-unsigned.conf.json"],
                       cwd=DESKTOP,env=env,stdout=subprocess.PIPE if fmt=="dmg" else None,
                       stderr=subprocess.STDOUT if fmt=="dmg" else None)
        if bundled.stdout:
            sys.stdout.buffer.write(bundled.stdout)
            sys.stdout.buffer.flush()
        bundled.check_returncode()
        extension = {"nsis":".exe"}.get(fmt,"."+fmt)
        packages = [p for p in (exe.parent/"bundle"/fmt).iterdir() if p.suffix.lower()==extension]
        if len(packages)!=1:
            raise ValueError("expected one installer")
        dest = out/f"desktop-release-{target}-{VERSION}{packages[0].suffix}"
        shutil.copy2(packages[0],dest)
        if fmt=="appimage":
            folder = root/"portable"
            (folder/"resources").mkdir(parents=True)
            (folder/"resources/portable").write_text("1\n")
            image = folder/"beloai-proctoring.AppImage"
            shutil.copy2(dest,image)
            image.chmod(0o755)
            launcher = folder/"beloai-proctoring"
            launcher.write_text('#!/bin/sh\nset -eu\nCDPATH= cd -- "$(dirname -- "$0")"\nexec ./beloai-proctoring.AppImage --appimage-extract-and-run "$@"\n')
            launcher.chmod(0o755)
            with tarfile.open(out/f"beloai-proctoring-{VERSION}-linux-x64.tar.gz","w:gz") as tar:
                for path in sorted(folder.iterdir()):
                    tar.add(path,arcname=path.name)
    artifacts = {p.name: digest(p.read_bytes()) for p in sorted(out.iterdir())}
    (out/"repack.json").write_text(json.dumps({
        "version": VERSION, "target": target, "source_sha": report["source_sha"],
        "input": report["file"], "input_sha256": report["sha256"],
        "configuration": digest(payload), "base_executable": digest(data),
        "provisioned_executable": configured, "artifacts": artifacts, "signed": False,
    }, indent=2)+"\n")
    write_sums(out)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target",choices=TARGETS)
    parser.add_argument("--source",type=Path)
    parser.add_argument("--config",type=Path)
    parser.add_argument("--out",type=Path,required=True)
    parser.add_argument("--stage",action="store_true",help="maintainer: export a universal binary")
    args=parser.parse_args()
    if args.stage:
        stage(args.target,args.out)
    elif args.config and args.source:
        package(args.target,args.source,args.config,args.out)
    else:
        parser.error("--source and --config required")
